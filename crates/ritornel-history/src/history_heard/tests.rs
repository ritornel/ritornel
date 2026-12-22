//! Who and what plays were heard as, on invented records and scrobbles:
//! an artist with no files, an album of the library's artist that it does
//! not have, a song credited to two artists, two namesakes, and a record
//! bought later.

use std::sync::Arc;

use ritornel_contract::{HeardAlbum, HeardArtist, HeardListParams, HeardOrder};
use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
use ritornel_store::{InvalidationSet, WriteScope};

use crate::testing::{CountingEntropy, FixedClock};
use crate::{
    Id, IngestOutcome, LibraryStore, Observations, ServerStore, Today, WriteRequest, ZonePeriodRow,
};

/// 2026-11-15 21:00:00 UTC.
const T0: i64 = 1_794_776_400_000;
const DAY: i64 = 86_400_000;

struct Rig {
    library: LibraryStore,
    account: Id,
    listener: Id,
}

fn rig() -> Rig {
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create_in_memory(
        &server,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let account = crate::History::new(&library)
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM listener LIMIT 1", [], |row| {
                    Ok(Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    // Where the listener was, so that a scrobble has a local date.
    crate::History::new(&library)
        .set_zone_periods(
            request("history.setTimeZones"),
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "Europe/London".to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |_| String::new(),
        )
        .unwrap();
    Rig {
        library,
        account,
        listener,
    }
}

fn request(method: &'static str) -> WriteRequest {
    WriteRequest {
        method,
        command: None,
        client: None,
    }
}

/// A scrobble of `title` by `artist` from `album`, `days` before now.
fn scrobble(days: i64, artist: &str, album: &str, title: &str) -> ImportRecord {
    let at_ms = T0 - days * DAY;
    let mut key = at_ms.to_be_bytes().to_vec();
    key.extend_from_slice(title.as_bytes());
    ImportRecord {
        source_key: key,
        played_at_ms: at_ms,
        track: TrackText {
            artist: artist.to_owned(),
            album: Some(album.to_owned()),
            title: title.to_owned(),
        },
        ids: Identifiers::default(),
        payload_json: format!("{{\"name\":\"{title}\"}}"),
    }
}

impl Rig {
    fn history(&self) -> crate::History<'_> {
        crate::History::new(&self.library)
    }

    fn ingest(&self, records: Vec<ImportRecord>) {
        let batch = Batch {
            records,
            span: Span {
                from_ms: T0 - 400 * DAY,
                to_ms: T0,
            },
            cursor: format!("{{\"readBefore\":{}}}", T0 / 1000),
        };
        match self
            .history()
            .ingest(Observations::Imports {
                account: self.account,
                batch: &batch,
                full: false,
            })
            .unwrap()
        {
            IngestOutcome::Imports(_) => {}
            IngestOutcome::Listen(_) => unreachable!(),
        }
        self.history().match_library().unwrap();
    }

    /// Writes a record with a file for each song, its credit and each
    /// song's naming `artists`, each a new artist of the library; and then,
    /// as a resolve does, moves what the change to the catalog moves.
    fn record(&self, artists: &[&str], title: &str, songs: &[&str]) {
        let artists: Vec<String> = artists.iter().map(|name| (*name).to_owned()).collect();
        let (title, songs) = (
            title.to_owned(),
            songs
                .iter()
                .map(|song| (*song).to_owned())
                .collect::<Vec<_>>(),
        );
        let scoped =
            request("test.record").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        self.library
            .write(scoped, move |write| {
                let (c, rev) = (write.connection(), write.rev());
                let new = || write.new_id().map(|id| id.as_bytes().to_vec());
                let source: Option<i64> = rusqlite::OptionalExtension::optional(c.query_row(
                    "SELECT id FROM source WHERE kind = 'folder'",
                    [],
                    |row| row.get(0),
                ))?;
                let source = match source {
                    Some(source) => source,
                    None => {
                        c.execute(
                            "INSERT INTO source (role, public_uuid, server_id, name, kind,
                                                 created_at_ms, rev)
                             VALUES ('root', ?1, (SELECT id FROM server LIMIT 1),
                                     'music', 'master', 0, ?2)",
                            (new()?, rev),
                        )?;
                        c.execute(
                            "INSERT INTO source (role, public_uuid, kind, name, root_id,
                                                    created_at_ms, rev)
                             VALUES ('items', ?1, 'folder', 'music', 1, 0, ?2)",
                            (new()?, rev),
                        )?;
                        c.last_insert_rowid()
                    }
                };
                c.execute(
                    "INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)",
                    (artists.join(" & "), rev),
                )?;
                let credit = c.last_insert_rowid();
                for (position, name) in artists.iter().enumerate() {
                    let artist_pid = new()?;
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                        (&artist_pid, rev),
                    )?;
                    let artist = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO artist (id, public_uuid, display_name, rev)
                         VALUES (?1, ?2, ?3, ?4)",
                        (artist, &artist_pid, name, rev),
                    )?;
                    c.execute(
                        "INSERT INTO artist_credit_name (artist_credit_id, position, artist_id,
                                                         credited_name, join_phrase, rev)
                         VALUES (?1, ?2, ?3, ?4, ' & ', ?5)",
                        (
                            credit,
                            i64::try_from(position).unwrap_or(0),
                            artist,
                            name,
                            rev,
                        ),
                    )?;
                }
                let group_pid = new()?;
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release_group', ?1, ?2)",
                    (&group_pid, rev),
                )?;
                let group = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO release_group (id, public_uuid, rev) VALUES (?1, ?2, ?3)",
                    (group, &group_pid, rev),
                )?;
                let release_pid = new()?;
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release', ?1, ?2)",
                    (&release_pid, rev),
                )?;
                let release = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO release (id, public_uuid, release_group_id,
                                          display_title, display_artist_credit_id, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    (release, &release_pid, group, &title, credit, rev),
                )?;
                c.execute(
                    "UPDATE release_group SET display_release_id = ?2 WHERE id = ?1",
                    (group, release),
                )?;
                for (number, song) in songs.iter().enumerate() {
                    let rec_pid = new()?;
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('recording', ?1, ?2)",
                        (&rec_pid, rev),
                    )?;
                    let recording = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO recording (id, public_uuid, display_title,
                                                display_artist_credit_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        (recording, &rec_pid, song, credit, rev),
                    )?;
                    let app_pid = new()?;
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('track', ?1, ?2)",
                        (&app_pid, rev),
                    )?;
                    let appearance = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO track
                           (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, display_disc_number, display_track_number,
                            display_duration_ms, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, 200000, ?8)",
                        (
                            appearance,
                            &app_pid,
                            recording,
                            release,
                            song,
                            credit,
                            i64::try_from(number).unwrap_or(0) + 1,
                            rev,
                        ),
                    )?;
                    c.execute(
                        "INSERT INTO source_item (public_uuid, source_id, item_kind,
                                                  provider_key, size_bytes, mtime_ms,
                                                  first_seen_at_ms, current_recording_id, rev)
                         VALUES (?1, ?2, 'file', ?3, 1000, 0, 0, ?4, ?5)",
                        (
                            new()?,
                            source,
                            format!("{title}/{song}.flac"),
                            recording,
                            rev,
                        ),
                    )?;
                    let item = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (?1, ?2, ?3, 'new', ?4)",
                    (item, recording, appearance, rev),
                    )?;
                }
                crate::history_store::catalog_changed(write, None)?;
                Ok(String::new())
            })
            .unwrap();
        self.history().match_library().unwrap();
    }

    fn artists(&self) -> Vec<HeardArtist> {
        self.history()
            .heard_artists(self.listener, HeardListParams::default(), self.today())
            .unwrap()
            .artists
    }

    fn albums(&self) -> Vec<HeardAlbum> {
        self.history()
            .heard_albums(self.listener, HeardListParams::default(), self.today())
            .unwrap()
            .albums
    }

    /// Every link, as the play's ID and what it links to, in order: what a
    /// rebuild must leave as it was.
    fn links(&self) -> Vec<String> {
        self.library
            .read(|connection| {
                let mut statement = connection.prepare(
                    "SELECT hex(pe.public_uuid) || ' ' || coalesce(ha.artist_id, ha.name_key)
                            || ' ' || coalesce(ha.library_artist_id, '-')
                            || ' ' || coalesce(pa.spelling, '') || ' ' || pa.counted
                            || ' ' || coalesce(pa.local_date_ymd, '-')
                            || ' ' || coalesce(pa.event_at_ms, '-')
                     FROM play_event_artist pa
                     JOIN play_event pe ON pe.id = pa.play_event_id
                     JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                     UNION ALL
                     SELECT hex(pe.public_uuid) || ' album ' || coalesce(h.release_group_id,
                            (SELECT coalesce(ha.artist_id, ha.name_key) FROM heard_artist ha
                             WHERE ha.id = h.heard_artist_id) || '/' || h.name_key)
                            || ' ' || coalesce(h.library_group_id, '-')
                            || ' ' || coalesce(pe.album_spelling, '')
                            || ' ' || (pe.counts = 1 AND pe.excluded = 0)
                            || ' ' || coalesce(pe.local_date_ymd, '-')
                            || ' ' || coalesce(pe.event_at_ms, '-')
                     FROM play_event pe
                     JOIN heard_album h ON h.id = pe.heard_album_id
                     ORDER BY 1",
                )?;
                let rows = statement.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    fn rebuild(&self) {
        self.history()
            .rebuild_history(request("history.rebuild"), false, |_| String::new())
            .unwrap();
    }

    /// Credits every song's appearance to Calla Brandt and Odile Castellan,
    /// a new artist of the library with no record of her own, as a change
    /// to the catalog does.
    fn credit_odile(&self) {
        let scoped =
            request("test.credit").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        self.library
            .write(scoped, |write| {
                let (c, rev) = (write.connection(), write.rev());
                let artist_pid = write.new_id()?.as_bytes().to_vec();
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                    (&artist_pid, rev),
                )?;
                let artist = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO artist (id, public_uuid, display_name, rev)
                     VALUES (?1, ?2, 'Odile Castellan', ?3)",
                    (artist, &artist_pid, rev),
                )?;
                c.execute(
                    "INSERT INTO artist_credit (display_text, rev)
                     VALUES ('Calla Brandt & Odile Castellan', ?1)",
                    [rev],
                )?;
                let credit = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO artist_credit_name (artist_credit_id, position, artist_id,
                                                     credited_name, rev)
                     SELECT ?1, 0, id, display_name, ?2 FROM artist
                     WHERE display_name = 'Calla Brandt'
                     UNION ALL SELECT ?1, 1, ?3, 'Odile Castellan', ?2",
                    (credit, rev, artist),
                )?;
                c.execute("UPDATE track SET display_artist_credit_id = ?1", [credit])?;
                crate::history_store::catalog_changed(write, None)?;
                Ok(String::new())
            })
            .unwrap();
    }

    /// Retires every file, as a scan that no longer finds them does, and
    /// says the write's revision.
    fn retire_files(&self) -> i64 {
        let scoped = request("test.retire").scoped(
            WriteScope::ItemsOnly,
            InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
        );
        self.library
            .write(scoped, |write| {
                write.connection().execute(
                    "UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file'",
                    [],
                )?;
                crate::history_heard::find_names_again(write.connection(), write.rev())?;
                Ok(String::new())
            })
            .unwrap()
            .revision
    }

    fn today(&self) -> Today {
        Today {
            now_ms: T0,
            year: 2026,
            month: 11,
            date: 20_261_115,
        }
    }
}

fn plays_of<'a>(artists: &'a [HeardArtist], name: &str) -> Vec<(&'a str, u64, bool)> {
    artists
        .iter()
        .filter(|artist| artist.name == name)
        .map(|artist| {
            (
                artist.key.as_str(),
                artist.heard.plays,
                artist.artist_id.is_some(),
            )
        })
        .collect()
}

#[test]
fn an_artist_with_no_files_is_heard_by_their_name_spelled_as_played_most() {
    let rig = rig();
    rig.ingest(vec![
        scrobble(3, "Odile Castellan", "Harbour", "Night Ferry"),
        scrobble(2, "odile castellan", "Harbour", "Paper Lanterns"),
        scrobble(1, "Odile Castellan", "Harbour", "Low Tide"),
    ]);
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Odile Castellan"),
        [("odile castellan", 3, false)]
    );
    let odile = &artists[0];
    assert_eq!(odile.heard.first_played_date.as_deref(), Some("2026-11-12"));
    assert_eq!(odile.heard.last_played_date.as_deref(), Some("2026-11-14"));
    let albums = rig.albums();
    assert_eq!(albums.len(), 1);
    assert_eq!(
        (
            albums[0].name.as_str(),
            albums[0].artist_name.as_str(),
            albums[0].heard.plays,
            albums[0].release_group_id
        ),
        ("Harbour", "Odile Castellan", 3, None)
    );
    // Their page, by their key, counts the same plays.
    let page = rig
        .history()
        .heard_artist_history(
            rig.listener,
            "odile castellan".to_owned(),
            rig.today(),
            |_, _| unreachable!("a name page lists no records"),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 3);
    let album = rig
        .history()
        .heard_album_history(
            rig.listener,
            "odile castellan".to_owned(),
            "harbour".to_owned(),
            rig.today(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(album.plays, 3);
    assert!(
        rig.history()
            .heard_artist_history(rig.listener, "nobody".to_owned(), rig.today(), |_, _| {
                unreachable!("an absent artist lists no records")
            })
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_album_the_library_lacks_is_heard_under_the_librarys_artist() {
    let rig = rig();
    rig.record(
        &["Calla Brandt"],
        "Glasshouse",
        &["Low Tide", "Paper Lanterns"],
    );
    rig.ingest(vec![
        // A song of the record the library has, which binds.
        scrobble(4, "Calla Brandt", "Glasshouse", "Low Tide"),
        // A song of a record it does not have, heard by its names.
        scrobble(3, "Calla Brandt", "Night Ferry", "Harbour Lights"),
        scrobble(2, "The Calla Brandt", "Night Ferry", "Harbour Lights"),
    ]);
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Calla Brandt"),
        [("calla brandt", 3, true)]
    );
    let mut albums: Vec<(String, u64, bool)> = rig
        .albums()
        .into_iter()
        .map(|album| {
            (
                album.name,
                album.heard.plays,
                album.release_group_id.is_some(),
            )
        })
        .collect();
    albums.sort();
    assert_eq!(
        albums,
        [
            ("Glasshouse".to_owned(), 1, true),
            ("Night Ferry".to_owned(), 2, false)
        ]
    );
    // The album heard by its name has its page under its artist's key, and
    // the artist's key answers with the library's artist.
    let page = rig
        .history()
        .heard_album_history(
            rig.listener,
            "calla brandt".to_owned(),
            "night ferry".to_owned(),
            rig.today(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 2);
    let artist = rig
        .history()
        .heard_artist_history(
            rig.listener,
            "calla brandt".to_owned(),
            rig.today(),
            |_, _| Ok(Vec::new()),
        )
        .unwrap()
        .unwrap();
    // The library's page counts the plays bound to its songs.
    assert_eq!(artist.plays, 1);
}

#[test]
fn a_song_credited_to_two_artists_counts_for_each() {
    let rig = rig();
    rig.record(
        &["Calla Brandt", "Odile Castellan"],
        "Two Rooms",
        &["Between Walls"],
    );
    rig.ingest(vec![scrobble(
        1,
        "Calla Brandt & Odile Castellan",
        "Two Rooms",
        "Between Walls",
    )]);
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Calla Brandt"),
        [("calla brandt", 1, true)]
    );
    assert_eq!(
        plays_of(&artists, "Odile Castellan"),
        [("odile castellan", 1, true)]
    );
    // The album the list gives is found again by its keys.
    let albums = rig.albums();
    assert_eq!(albums.len(), 1);
    let page = rig
        .history()
        .heard_album_history(
            rig.listener,
            albums[0].artist_key.clone(),
            albums[0].key.clone(),
            rig.today(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 1);
}

#[test]
fn a_bound_play_follows_the_credit_of_the_appearance_it_was_heard_from() {
    let rig = rig();
    rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
    rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
    assert_eq!(plays_of(&rig.artists(), "Odile Castellan"), []);
    // The edition's credit names a second artist, which the catalog's
    // change carries to the play without moving its binding.
    rig.credit_odile();
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Calla Brandt"),
        [("calla brandt", 1, true)]
    );
    assert_eq!(
        plays_of(&artists, "Odile Castellan"),
        [("odile castellan", 1, true)]
    );
    // Her key, as the list gives it, finds her page, though she has no
    // record of her own, and it counts her play as the list does.
    let page = rig
        .history()
        .heard_artist_history(
            rig.listener,
            "odile castellan".to_owned(),
            rig.today(),
            |_, _| Ok(Vec::new()),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 1);
    let incremental = rig.links();
    rig.rebuild();
    assert_eq!(rig.links(), incremental);
}

#[test]
fn of_two_namesakes_neither_takes_a_play_by_name() {
    let rig = rig();
    rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
    rig.record(&["Moss Arcade"], "Second Tide", &["Salt Road"]);
    // A song neither has: the name finds two artists, and stays a name.
    rig.ingest(vec![scrobble(1, "Moss Arcade", "Elsewhere", "Not Theirs")]);
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Moss Arcade"),
        [("moss arcade", 1, false)]
    );
    // Its key answers with the name, not either artist.
    let page = rig
        .history()
        .heard_artist_history(
            rig.listener,
            "moss arcade".to_owned(),
            rig.today(),
            |_, _| unreachable!("a name page lists no records"),
        )
        .unwrap()
        .unwrap();
    assert_eq!((page.plays, page.records.len()), (1, 0));
}

#[test]
fn a_record_bought_later_takes_its_plays_and_its_row_stays_one() {
    let rig = rig();
    rig.ingest(vec![
        scrobble(5, "Calla Brandt", "Glasshouse", "Low Tide"),
        scrobble(4, "Calla Brandt", "Glasshouse", "Paper Lanterns"),
        // A bonus track the edition bought lacks.
        scrobble(3, "Calla Brandt", "Glasshouse", "Hidden Room"),
    ]);
    let before = rig.albums();
    assert_eq!(before.len(), 1);
    assert_eq!(
        (before[0].heard.plays, before[0].release_group_id),
        (3, None)
    );
    let incremental = rig.links();
    rig.rebuild();
    assert_eq!(rig.links(), incremental, "a rebuild links as ingest did");

    rig.record(
        &["Calla Brandt"],
        "Glasshouse",
        &["Low Tide", "Paper Lanterns"],
    );
    let after = rig.albums();
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].heard.plays, 3);
    assert!(after[0].release_group_id.is_some());
    assert_eq!(after[0].key, before[0].key);
    let artists = rig.artists();
    assert_eq!(
        plays_of(&artists, "Calla Brandt"),
        [("calla brandt", 3, true)]
    );
    // Two of the three are bound to its songs; the bonus track is found by
    // its names.
    let bound = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event WHERE recording_id IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(bound, 2);
    let incremental = rig.links();
    rig.rebuild();
    assert_eq!(
        rig.links(),
        incremental,
        "a rebuild links as the change did"
    );
}

#[test]
fn a_list_is_ordered_as_asked_and_paged() {
    let rig = rig();
    rig.ingest(vec![
        scrobble(30, "Odile Castellan", "Harbour", "Night Ferry"),
        scrobble(20, "Calla Brandt", "Glasshouse", "Low Tide"),
        scrobble(19, "Calla Brandt", "Glasshouse", "Paper Lanterns"),
        scrobble(10, "Søren Dunmore", "Lowlands", "Fen"),
    ]);
    let names = |order: HeardOrder, offset: u32| -> Vec<String> {
        rig.history()
            .heard_artists(
                rig.listener,
                HeardListParams {
                    order: Some(order),
                    limit: Some(2),
                    offset: Some(offset),
                    ..HeardListParams::default()
                },
                rig.today(),
            )
            .unwrap()
            .artists
            .into_iter()
            .map(|artist| artist.name)
            .collect()
    };
    assert_eq!(
        names(HeardOrder::Plays, 0),
        ["Calla Brandt", "Odile Castellan"]
    );
    assert_eq!(names(HeardOrder::Plays, 2), ["Søren Dunmore"]);
    assert_eq!(
        names(HeardOrder::First, 0),
        ["Odile Castellan", "Calla Brandt"]
    );
    assert_eq!(
        names(HeardOrder::Last, 0),
        ["Søren Dunmore", "Calla Brandt"]
    );
    assert_eq!(
        rig.history()
            .heard_artists(rig.listener, HeardListParams::default(), rig.today())
            .unwrap()
            .total,
        3
    );
}

#[test]
fn a_name_of_an_artist_a_song_credits_is_theirs_whichever_came_first() {
    for credited_first in [false, true] {
        let rig = rig();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.credit_odile();
        let named = || {
            vec![
                scrobble(3, "Odile Castellan", "Harbour", "Night Ferry"),
                scrobble(2, "Odile Castellan", "Harbour", "Paper Lanterns"),
            ]
        };
        let bound = || vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")];
        if credited_first {
            rig.ingest(bound());
            rig.ingest(named());
        } else {
            // Her name is heard before any play names her as the library's.
            rig.ingest(named());
            rig.ingest(bound());
        }
        assert_eq!(
            plays_of(&rig.artists(), "Odile Castellan"),
            [("odile castellan", 3, true)],
            "credited first: {credited_first}"
        );
        // Her key finds her, the library's artist, and her album heard by
        // its name is found under it.
        let page = rig
            .history()
            .heard_artist_history(
                rig.listener,
                "odile castellan".to_owned(),
                rig.today(),
                |_, _| Ok(Vec::new()),
            )
            .unwrap()
            .unwrap();
        assert_eq!(page.plays, 1, "the library's page counts the bound play");
        let album = rig
            .history()
            .heard_album_history(
                rig.listener,
                "odile castellan".to_owned(),
                "harbour".to_owned(),
                rig.today(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(album.plays, 2);
        let incremental = rig.links();
        rig.rebuild();
        assert_eq!(rig.links(), incremental);
    }
}

#[test]
fn a_record_whose_files_are_retired_stays_one_entry_found_by_its_keys() {
    let rig = rig();
    rig.record(
        &["Calla Brandt"],
        "Glasshouse",
        &["Low Tide", "Paper Lanterns"],
    );
    rig.ingest(vec![
        scrobble(3, "Calla Brandt", "Glasshouse", "Low Tide"),
        // A bonus track the edition lacks, heard by its names.
        scrobble(2, "Calla Brandt", "Glasshouse", "Hidden Room"),
    ]);
    rig.retire_files();
    let albums = rig.albums();
    assert_eq!(albums.len(), 1, "{albums:?}");
    assert_eq!(
        (albums[0].heard.plays, albums[0].release_group_id.is_some()),
        (2, true)
    );
    assert_eq!(
        plays_of(&rig.artists(), "Calla Brandt"),
        [("calla brandt", 2, true)]
    );
    let page = rig
        .history()
        .heard_album_history(
            rig.listener,
            albums[0].artist_key.clone(),
            albums[0].key.clone(),
            rig.today(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 1, "the library's page counts the bound play");
}

#[test]
fn a_play_stamped_after_today_is_never_first_or_last_heard() {
    let rig = rig();
    let mut soon = scrobble(0, "Odile Castellan", "Harbour", "Low Tide");
    soon.played_at_ms = T0 + 3 * 3_600_000;
    rig.ingest(vec![
        scrobble(2, "Odile Castellan", "Harbour", "Night Ferry"),
        // Stamped a year on, by a wrong clock, and three hours on.
        scrobble(-365, "Odile Castellan", "Harbour", "Paper Lanterns"),
        soon,
    ]);
    let artists = rig.artists();
    let odile = &artists[0];
    assert_eq!(odile.heard.plays, 3);
    assert_eq!(odile.heard.first_played_date.as_deref(), Some("2026-11-13"));
    assert_eq!(odile.heard.last_played_date.as_deref(), Some("2026-11-13"));
    let albums = rig.albums();
    assert_eq!(
        albums[0].heard.last_played_date.as_deref(),
        Some("2026-11-13")
    );
}

#[test]
fn a_song_merged_into_another_is_counted_on_the_page_of_the_artist_it_was_heard_as() {
    let rig = rig();
    rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
    rig.credit_odile();
    rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
    // The song's recording is merged into another, credited to Calla
    // Brandt alone; the appearance it was heard from still credits Odile
    // Castellan too.
    let scoped = request("test.merge").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, |write| {
            let (c, rev) = (write.connection(), write.rev());
            let merged_pid = write.new_id()?.as_bytes().to_vec();
            c.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('recording', ?1, ?2)",
                (&merged_pid, rev),
            )?;
            let merged = c.last_insert_rowid();
            c.execute(
                "INSERT INTO recording (id, public_uuid, display_title,
                                        display_artist_credit_id, rev)
                 SELECT ?1, ?2, display_title, display_artist_credit_id, ?3
                 FROM recording WHERE display_title = 'Low Tide'",
                (merged, &merged_pid, rev),
            )?;
            c.execute(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 SELECT id, 'recording', ?1, ?2 FROM recording
                 WHERE display_title = 'Low Tide' AND id <> ?1",
                (merged, rev),
            )?;
            crate::history_store::catalog_changed(write, None)?;
            Ok(String::new())
        })
        .unwrap();
    let held: i64 = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event pe JOIN recording r ON r.id = pe.recording_id
                 WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
                   AND r.display_title = 'Low Tide'
                   AND pe.track_id IS NOT NULL",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(held, 1, "the play holds the recording it was merged into");
    assert_eq!(
        plays_of(&rig.artists(), "Odile Castellan"),
        [("odile castellan", 1, true)]
    );
    let page = rig
        .history()
        .heard_artist_history(
            rig.listener,
            "odile castellan".to_owned(),
            rig.today(),
            |_, _| Ok(Vec::new()),
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.plays, 1);
}

/// A change to the catalog moves only what it says it changed, and leaves
/// what a rebuild would.
mod scoped {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ritornel_domain::history::PlayRule;
    use ritornel_store::{BindingRecord, CatalogDurableDelta, HistoryInputs};
    use ritornel_store::{InvalidationSet, WriteScope};

    use super::*;
    use crate::history_projector::Phase;

    /// A rig whose library runs history's hook, as the server's does, and
    /// counts its runs.
    fn hooked() -> (Rig, Arc<AtomicUsize>) {
        let rig = rig();
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        rig.library
            .on_history_input_change(Arc::new(move |write, inputs| {
                counted.fetch_add(1, Ordering::Relaxed);
                crate::history_store::catalog_changed(write, inputs)
            }));
        (rig, runs)
    }

    fn history(inputs: HistoryInputs) -> CatalogDurableDelta {
        CatalogDurableDelta {
            history: inputs,
            ..CatalogDurableDelta::default()
        }
    }

    fn names(names: &[&str]) -> HistoryInputs {
        HistoryInputs {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            ..HistoryInputs::default()
        }
    }

    fn entities(entities: Vec<i64>) -> HistoryInputs {
        HistoryInputs {
            entities,
            ..HistoryInputs::default()
        }
    }

    impl Rig {
        /// Runs `sql` as a catalog projection that commits `delta`.
        fn project(&self, sql: &[&str], delta: CatalogDurableDelta) {
            let sql: Vec<String> = sql.iter().map(|sql| (*sql).to_owned()).collect();
            let catalog = self.id("SELECT catalog_revision FROM library_meta");
            self.library
                .commit_catalog_projection(
                    request("test.project"),
                    catalog,
                    Vec::new(),
                    None,
                    move |projection, _| {
                        for statement in &sql {
                            projection.execute(statement, [])?;
                        }
                        Ok(((), delta))
                    },
                )
                .unwrap();
        }

        fn id(&self, sql: &str) -> i64 {
            let sql = sql.to_owned();
            self.library
                .read(move |connection| Ok(connection.query_row(&sql, [], |row| row.get(0))?))
                .unwrap()
        }

        fn revision(&self) -> i64 {
            self.id("SELECT history_input_revision FROM library_meta")
        }

        /// Each name heard, and the library's artist or record it is found
        /// to be.
        fn found(&self) -> Vec<String> {
            self.library
                .read(|connection| {
                    let mut statement = connection.prepare(
                        "SELECT h.name_key || ' ' || coalesce(a.display_name, '-')
                         FROM heard_artist h LEFT JOIN artist a ON a.id = h.library_artist_id
                         WHERE h.name_key IS NOT NULL
                         UNION ALL
                         SELECT ha.name_key || '/' || h.name_key || ' '
                                || coalesce((SELECT r.display_title || ' by ' || c.display_text
                                             FROM release r
                                             JOIN artist_credit c
                                               ON c.id = r.display_artist_credit_id
                                             WHERE r.release_group_id = h.library_group_id), '-')
                         FROM heard_album h JOIN heard_artist ha ON ha.id = h.heard_artist_id
                         ORDER BY 1",
                    )?;
                    let rows = statement.query_map([], |row| row.get(0))?;
                    Ok(rows.collect::<Result<_, _>>()?)
                })
                .unwrap()
        }

        /// Every play derived, with its links: what a rebuild must leave as
        /// the change left it.
        fn derived(&self) -> Vec<String> {
            let mut derived = self.library.read(crate::history_store::derived).unwrap();
            derived.extend(self.links());
            derived.extend(self.found());
            derived
        }

        fn rebuilds_alike(&self) {
            let incremental = self.derived();
            self.rebuild();
            assert_eq!(self.derived(), incremental);
        }

        fn sql(&self, sql: &str) {
            let sql = sql.to_owned();
            let scoped =
                request("test.sql").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            self.library
                .write(scoped, move |write| {
                    write.connection().execute_batch(&sql)?;
                    Ok(String::new())
                })
                .unwrap();
        }

        /// A new artist of the library, credited on nothing yet, and their
        /// own credit.
        fn credit(&self, name: &str) -> i64 {
            let name = name.to_owned();
            let scoped =
                request("test.artist").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            self.library
                .write(scoped, move |write| {
                    let (c, rev) = (write.connection(), write.rev());
                    let pid = write.new_id()?.as_bytes().to_vec();
                    c.execute(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES ('artist', ?1, ?2)",
                        (&pid, rev),
                    )?;
                    let artist = c.last_insert_rowid();
                    c.execute(
                        "INSERT INTO artist (id, public_uuid, display_name, rev)
                         VALUES (?1, ?2, ?3, ?4)",
                        (artist, &pid, &name, rev),
                    )?;
                    c.execute(
                        "INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)",
                        (&name, rev),
                    )?;
                    c.execute(
                        "INSERT INTO artist_credit_name (artist_credit_id, position, artist_id,
                                                         credited_name, rev)
                         VALUES (?1, 0, ?2, ?3, ?4)",
                        (c.last_insert_rowid(), artist, &name, rev),
                    )?;
                    Ok(String::new())
                })
                .unwrap();
            self.id("SELECT max(id) FROM artist_credit")
        }

        /// Binds the scrobble to the song `title` by a correction, and says
        /// the correction.
        fn pin_to(&self, title: &str) -> Id {
            let title = title.to_owned();
            let (endpoint, key, recording) = self
                .library
                .read(move |connection| {
                    Ok(connection.query_row(
                        "SELECT e.public_uuid, o.external_key,
                                (SELECT public_uuid FROM recording WHERE display_title = ?1)
                         FROM history_observation o
                         JOIN history_endpoint e ON e.id = o.endpoint_id
                         WHERE o.kind = 'scrobble_import'",
                        [title],
                        |row| {
                            let id = |at| row.get(at).map(Id::from_bytes);
                            Ok((id(0)?, row.get::<_, Vec<u8>>(1)?, id(2)?))
                        },
                    )?)
                })
                .unwrap();
            let targets = crate::CorrectionTargets::Observations(vec![(endpoint, key)]);
            let request = request("history.correct");
            self.history()
                .set_observation_recording(request, targets, Some(recording), None, None)
                .unwrap()
                .1
        }

        /// The import's source item a scrobble of `title` was bound by.
        fn scrobbled(&self, title: &str) -> i64 {
            self.id(&format!(
                "SELECT o.source_item_id FROM history_observation o
                 JOIN play_event_observation x ON x.observation_id = o.id
                 JOIN play_event pe ON pe.id = x.play_event_id
                 JOIN recording r ON r.id = pe.recording_id
                 WHERE r.display_title = '{title}'"
            ))
        }
    }

    #[test]
    fn title_edit_runs_no_hook() {
        let (rig, runs) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
        let (ran, revision) = (runs.load(Ordering::Relaxed), rig.revision());
        rig.project(
            &["UPDATE recording SET display_title = 'Low Tide (Live)'"],
            CatalogDurableDelta::default(),
        );
        assert_eq!(runs.load(Ordering::Relaxed), ran);
        assert_eq!(rig.revision(), revision);
        rig.rebuilds_alike();
    }

    #[test]
    fn artist_rename_moves_names_both_ways() {
        let (rig, runs) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
        rig.record(&["Moss Arcade"], "Second Tide", &["Salt Road"]);
        rig.ingest(vec![
            scrobble(4, "Calla Brandt", "Night Ferry", "Harbour Lights"),
            scrobble(3, "Wren Hollow", "Fields", "Oak"),
            scrobble(2, "Moss Arcade", "Elsewhere", "Not Theirs"),
        ]);
        assert_eq!(
            rig.found(),
            [
                "calla brandt Calla Brandt",
                "calla brandt/night ferry -",
                "moss arcade -",
                "moss arcade/elsewhere -",
                "wren hollow -",
                "wren hollow/fields -"
            ]
        );
        let (ran, revision) = (runs.load(Ordering::Relaxed), rig.revision());
        // Calla Brandt takes a name heard; of two namesakes, one is renamed,
        // so the other takes theirs.
        rig.project(
            &[
                "UPDATE artist SET display_name = 'Wren Hollow'
                 WHERE display_name = 'Calla Brandt'",
                "UPDATE artist SET display_name = 'Moss Arcadia'
                 WHERE id = (SELECT max(id) FROM artist WHERE display_name = 'Moss Arcade')",
            ],
            history(names(&[
                "Calla Brandt",
                "Wren Hollow",
                "Moss Arcade",
                "Moss Arcadia",
            ])),
        );
        assert_eq!(runs.load(Ordering::Relaxed), ran + 1);
        assert!(rig.revision() > revision);
        assert_eq!(
            rig.found(),
            [
                "calla brandt -",
                "calla brandt/night ferry -",
                "moss arcade Moss Arcade",
                "moss arcade/elsewhere -",
                "wren hollow Wren Hollow",
                "wren hollow/fields -"
            ]
        );
        rig.rebuilds_alike();
        // A rename that makes a name two artists' leaves it no one's.
        rig.project(
            &["UPDATE artist SET display_name = 'Moss Arcade' WHERE display_name = 'Wren Hollow'"],
            history(names(&["Wren Hollow", "Moss Arcade"])),
        );
        assert_eq!(
            rig.found(),
            [
                "calla brandt -",
                "calla brandt/night ferry -",
                "moss arcade -",
                "moss arcade/elsewhere -",
                "wren hollow -",
                "wren hollow/fields -"
            ]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn release_rename_moves_albums_both_ways_under_their_artist() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Odile Castellan"], "Harbour", &["Night Ferry"]);
        rig.ingest(vec![
            scrobble(4, "Calla Brandt", "Glasshouse", "Hidden Room"),
            scrobble(3, "Calla Brandt", "Harbour", "Far Shore"),
            scrobble(2, "Odile Castellan", "Harbour", "Deep Water"),
        ]);
        assert_eq!(
            rig.found(),
            [
                "calla brandt Calla Brandt",
                "calla brandt/glasshouse Glasshouse by Calla Brandt",
                "calla brandt/harbour -",
                "odile castellan Odile Castellan",
                "odile castellan/harbour Harbour by Odile Castellan"
            ]
        );
        let glasshouse = rig.id("SELECT id FROM release WHERE display_title = 'Glasshouse'");
        rig.project(
            &["UPDATE release SET display_title = 'Harbour' WHERE display_title = 'Glasshouse'"],
            history(entities(vec![glasshouse])),
        );
        assert_eq!(
            rig.found(),
            [
                "calla brandt Calla Brandt",
                "calla brandt/glasshouse -",
                "calla brandt/harbour Harbour by Calla Brandt",
                "odile castellan Odile Castellan",
                "odile castellan/harbour Harbour by Odile Castellan"
            ]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn regrouped_release_relinks_plays_heard_from_it() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Calla Brandt"], "Harbour", &["Night Ferry"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
        let glasshouse = rig.id("SELECT id FROM release WHERE display_title = 'Glasshouse'");
        rig.project(
            &["UPDATE release SET release_group_id =
                 (SELECT release_group_id FROM release WHERE display_title = 'Harbour')
               WHERE display_title = 'Glasshouse'"],
            history(entities(vec![glasshouse])),
        );
        let heard_from = rig.id("SELECT h.release_group_id FROM play_event pe
             JOIN heard_album h ON h.id = pe.heard_album_id");
        assert_eq!(
            heard_from,
            rig.id("SELECT release_group_id FROM release WHERE display_title = 'Harbour'")
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn credit_change_relinks_only_plays_it_credits() {
        let (rig, _) = hooked();
        rig.record(
            &["Calla Brandt"],
            "Glasshouse",
            &["Low Tide", "Paper Lanterns"],
        );
        rig.record(&["Odile Castellan"], "Harbour", &["Night Ferry"]);
        rig.ingest(vec![
            scrobble(3, "Calla Brandt", "Glasshouse", "Low Tide"),
            scrobble(2, "Calla Brandt", "Glasshouse", "Paper Lanterns"),
            scrobble(1, "Odile Castellan", "Harbour", "Night Ferry"),
        ]);
        let untouched = "SELECT max(pa.rev) FROM play_event_artist pa
                         JOIN play_event pe ON pe.id = pa.play_event_id
                         JOIN recording r ON r.id = pe.recording_id
                         WHERE r.display_title = 'Night Ferry'";
        let before = rig.id(untouched);
        let odile =
            "(SELECT display_artist_credit_id FROM release WHERE display_title = 'Harbour')";
        // The appearance's credit, which a play heard from it follows.
        let appearance = rig.id("SELECT id FROM track WHERE display_title = 'Low Tide'");
        rig.project(
            &[&format!(
                "UPDATE track SET display_artist_credit_id = {odile}
                 WHERE display_title = 'Low Tide'"
            )],
            history(entities(vec![appearance])),
        );
        assert_eq!(
            plays_of(&rig.artists(), "Odile Castellan"),
            [("odile castellan", 2, true)]
        );
        rig.rebuilds_alike();
        // The recording's, which a play follows when its appearance credits
        // no one.
        let lanterns = [
            rig.id("SELECT id FROM track WHERE display_title = 'Paper Lanterns'"),
            rig.id("SELECT id FROM recording WHERE display_title = 'Paper Lanterns'"),
        ];
        rig.project(
            &[
                "UPDATE track SET display_artist_credit_id = NULL
                 WHERE display_title = 'Paper Lanterns'",
                &format!(
                    "UPDATE recording SET display_artist_credit_id = {odile}
                     WHERE display_title = 'Paper Lanterns'"
                ),
            ],
            history(entities(lanterns.to_vec())),
        );
        assert_eq!(
            plays_of(&rig.artists(), "Odile Castellan"),
            [("odile castellan", 3, true)]
        );
        assert_eq!(rig.id(untouched), before, "a play credited alike is left");
        rig.rebuilds_alike();
    }

    #[test]
    fn merges_move_everything() {
        let (rig, _) = hooked();
        rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
        rig.record(&["Moss Arcade"], "Second Tide", &["Salt Road"]);
        rig.ingest(vec![
            scrobble(3, "Moss Arcade", "Tin Weather", "Paper Kites"),
            scrobble(2, "Moss Arcade", "Second Tide", "Salt Road"),
            scrobble(1, "Moss Arcade", "Elsewhere", "Not Theirs"),
        ]);
        assert_eq!(rig.found(), ["moss arcade -", "moss arcade/elsewhere -"]);
        // The second artist, their record and its song merge into the
        // first's, which the store learns from the realignment it is asked
        // for.
        rig.project(
            &[
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 SELECT max(id), 'artist', min(id), 1 FROM artist",
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 SELECT max(id), 'release_group', min(id), 1 FROM release_group",
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 SELECT max(id), 'recording', min(id), 1 FROM recording",
            ],
            CatalogDurableDelta {
                align_source_items: true,
                ..CatalogDurableDelta::default()
            },
        );
        assert_eq!(
            rig.found(),
            ["moss arcade Moss Arcade", "moss arcade/elsewhere -"]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn placement_move_rebinds_its_plays_alone() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Odile Castellan"], "Harbour", &["Night Ferry"]);
        rig.ingest(vec![
            scrobble(2, "Calla Brandt", "Glasshouse", "Low Tide"),
            scrobble(1, "Odile Castellan", "Harbour", "Night Ferry"),
        ]);
        // The same song, on Odile Castellan's record too.
        let scoped =
            request("test.appearance").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        rig.library
            .write(scoped, |write| {
                let (c, rev) = (write.connection(), write.rev());
                c.execute(
                    "INSERT INTO entity (kind, public_uuid, rev) VALUES ('track', ?1, ?2)",
                    (write.new_id()?.as_bytes().to_vec(), rev),
                )?;
                c.execute(
                    "INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title,
                        display_artist_credit_id, rev)
                     SELECT ?1, (SELECT public_uuid FROM entity WHERE id = ?1), ta.recording_id,
                            r.id, ta.display_title, ta.display_artist_credit_id, ?2
                     FROM track ta, release r
                     WHERE ta.display_title = 'Low Tide' AND r.display_title = 'Harbour'",
                    (c.last_insert_rowid(), rev),
                )?;
                Ok(String::new())
            })
            .unwrap();
        let moved = |recording: &str, appearance: &str| BindingRecord {
            source_item_id: rig.scrobbled("Low Tide"),
            recording_id: rig.id(&format!(
                "SELECT id FROM recording WHERE display_title = '{recording}'"
            )),
            effective_recording_id: rig.id(&format!(
                "SELECT id FROM recording WHERE display_title = '{recording}'"
            )),
            appearance_id: Some(rig.id(&format!(
                "SELECT max(ta.id) FROM track ta JOIN release r ON r.id = ta.release_id
                 WHERE ta.display_title = '{recording}' AND r.display_title = '{appearance}'"
            ))),
            release_id: None,
            release_group_id: None,
            method: "new",
            needs_review: false,
            across_albums: false,
        };
        let on_harbour = "SELECT count(*) FROM play_event pe
                          JOIN heard_album h ON h.id = pe.heard_album_id
                          JOIN release r ON r.release_group_id = h.release_group_id
                          WHERE r.display_title = 'Harbour'";
        // Same song, another record.
        let same = moved("Low Tide", "Harbour");
        rig.project(
            &[],
            CatalogDurableDelta {
                bindings: vec![same],
                ..CatalogDurableDelta::default()
            },
        );
        assert_eq!(rig.id(on_harbour), 2);
        rig.rebuilds_alike();
        // Another song.
        let other = moved("Night Ferry", "Harbour");
        rig.project(
            &[],
            CatalogDurableDelta {
                bindings: vec![other],
                ..CatalogDurableDelta::default()
            },
        );
        assert_eq!(
            plays_of(&rig.artists(), "Odile Castellan"),
            [("odile castellan", 2, true)]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn detached_appearance_leaves_album_to_names() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
        let recording = rig.id("SELECT id FROM recording WHERE display_title = 'Low Tide'");
        let item = rig.scrobbled("Low Tide");
        rig.project(
            &[],
            CatalogDurableDelta {
                bindings: vec![BindingRecord {
                    source_item_id: item,
                    recording_id: recording,
                    effective_recording_id: recording,
                    appearance_id: None,
                    release_id: None,
                    release_group_id: None,
                    method: "new",
                    needs_review: false,
                    across_albums: false,
                }],
                ..CatalogDurableDelta::default()
            },
        );
        assert_eq!(
            rig.found(),
            [
                "calla brandt Calla Brandt",
                "calla brandt/glasshouse Glasshouse by Calla Brandt"
            ]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn retired_files_find_names_again_in_the_write_that_retires_them() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Night Ferry", "Harbour")]);
        assert_eq!(
            rig.found(),
            ["calla brandt Calla Brandt", "calla brandt/night ferry -"]
        );
        let retired = rig.retire_files();
        assert_eq!(
            rig.found(),
            ["calla brandt -", "calla brandt/night ferry -"]
        );
        assert_eq!(rig.revision(), retired);
        rig.rebuilds_alike();
    }

    #[test]
    fn release_no_file_reaches_finds_names_again() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Night Ferry", "Harbour")]);
        // A scan cut off before it found names again.
        rig.sql("UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file'");
        assert_eq!(
            rig.found(),
            ["calla brandt Calla Brandt", "calla brandt/night ferry -"]
        );
        // The projection that follows says the release is reached no more.
        let glasshouse = rig.id("SELECT id FROM release WHERE display_title = 'Glasshouse'");
        rig.project(&[], history(entities(vec![glasshouse])));
        assert_eq!(
            rig.found(),
            ["calla brandt -", "calla brandt/night ferry -"]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn recredited_release_moves_names_from_one_artist_to_another() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Odile Castellan"], "Harbour", &["Night Ferry"]);
        rig.ingest(vec![
            scrobble(2, "Calla Brandt", "Glasshouse", "Hidden Room"),
            scrobble(1, "Odile Castellan", "Glasshouse", "Deep Water"),
        ]);
        assert_eq!(
            rig.found(),
            [
                "calla brandt Calla Brandt",
                "calla brandt/glasshouse Glasshouse by Calla Brandt",
                "odile castellan Odile Castellan",
                "odile castellan/glasshouse -"
            ]
        );
        let glasshouse = "SELECT display_artist_credit_id FROM release
                          WHERE display_title = 'Glasshouse'";
        let inputs = HistoryInputs {
            credits: vec![rig.id(glasshouse)],
            entities: vec![rig.id("SELECT id FROM release WHERE display_title = 'Glasshouse'")],
            ..HistoryInputs::default()
        };
        rig.project(
            &["UPDATE release SET display_artist_credit_id =
                 (SELECT display_artist_credit_id FROM release WHERE display_title = 'Harbour')
               WHERE display_title = 'Glasshouse'"],
            history(inputs),
        );
        assert_eq!(
            rig.found(),
            [
                "calla brandt -",
                "calla brandt/glasshouse -",
                "odile castellan Odile Castellan",
                "odile castellan/glasshouse Glasshouse by Odile Castellan"
            ]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn first_and_last_bound_play_of_an_artist_find_only_their_names_again() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
        rig.ingest(vec![
            scrobble(3, "Calla Brandt", "Glasshouse", "Low Tide"),
            scrobble(2, "Wren Hollow", "Fields", "Oak"),
            scrobble(1, "Moss Arcade", "Elsewhere", "Not Theirs"),
        ]);
        let (calla, wren) = (
            rig.id(
                "SELECT display_artist_credit_id FROM release WHERE display_title = 'Glasshouse'",
            ),
            rig.credit("Wren Hollow"),
        );
        let low_tide = rig.id("SELECT id FROM track WHERE display_title = 'Low Tide'");
        // A name the change does not reach, found wrong on purpose, is left.
        let astray = "UPDATE heard_artist SET library_artist_id = NULL
                      WHERE name_key = 'moss arcade'";
        let mend = "UPDATE heard_artist SET library_artist_id =
                      (SELECT id FROM artist WHERE display_name = 'Moss Arcade')
                    WHERE name_key = 'moss arcade'";
        let credit = |credit: i64, found: &[&str]| {
            rig.sql(astray);
            rig.project(
                &[&format!(
                    "UPDATE track SET display_artist_credit_id = {credit}
                     WHERE id = {low_tide}"
                )],
                history(entities(vec![low_tide])),
            );
            assert_eq!(rig.found(), found);
            rig.sql(mend);
            rig.rebuilds_alike();
        };
        // Wren Hollow's first bound play makes their name theirs.
        credit(
            wren,
            &[
                "moss arcade -",
                "moss arcade/elsewhere -",
                "wren hollow Wren Hollow",
                "wren hollow/fields -",
            ],
        );
        // And their last leaves it no one's.
        credit(
            calla,
            &[
                "moss arcade -",
                "moss arcade/elsewhere -",
                "wren hollow -",
                "wren hollow/fields -",
            ],
        );
    }

    #[test]
    fn standing_correction_holds_its_play_and_a_revoked_one_scopes_nothing() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.record(&["Odile Castellan"], "Harbour", &["Night Ferry"]);
        rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
        rig.ingest(vec![scrobble(1, "Calla Brandt", "Glasshouse", "Low Tide")]);
        let correction = rig.pin_to("Night Ferry");
        assert_eq!(
            plays_of(&rig.artists(), "Odile Castellan"),
            [("odile castellan", 1, true)]
        );
        // The song it is bound to is credited anew, which no file of the
        // play's is placed on.
        let ferry = rig.id("SELECT id FROM recording WHERE display_title = 'Night Ferry'");
        rig.project(
            &["UPDATE recording SET display_artist_credit_id =
                 (SELECT display_artist_credit_id FROM release WHERE display_title = 'Tin Weather')
               WHERE display_title = 'Night Ferry'"],
            history(entities(vec![ferry])),
        );
        assert_eq!(
            plays_of(&rig.artists(), "Moss Arcade"),
            [("moss arcade", 1, true)]
        );
        rig.rebuilds_alike();
        // The play's own file moves, and the correction holds it.
        let kites = rig.id("SELECT id FROM recording WHERE display_title = 'Paper Kites'");
        rig.project(
            &[],
            CatalogDurableDelta {
                bindings: vec![BindingRecord {
                    source_item_id: rig.scrobbled("Night Ferry"),
                    recording_id: kites,
                    effective_recording_id: kites,
                    appearance_id: None,
                    release_id: None,
                    release_group_id: None,
                    method: "new",
                    needs_review: false,
                    across_albums: false,
                }],
                ..CatalogDurableDelta::default()
            },
        );
        assert_eq!(
            rig.id("SELECT r.display_title = 'Night Ferry' FROM play_event pe
                    JOIN recording r ON r.id = pe.recording_id"),
            1
        );
        rig.rebuilds_alike();
        // Once it is revoked, no correction stands to look past the plays
        // of what changed.
        rig.history()
            .revoke_correction(request("history.revoke"), correction, None)
            .unwrap();
        let has_overrides = rig
            .library
            .read(crate::history_store::has_active_recording_overrides)
            .unwrap();
        assert!(!has_overrides);
        rig.rebuilds_alike();
    }

    #[test]
    fn rebuilt_display_moves_everything() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![scrobble(1, "Wren Hollow", "Fields", "Oak")]);
        rig.project(
            &["UPDATE artist SET display_name = 'Wren Hollow' WHERE display_name = 'Calla Brandt'"],
            history(HistoryInputs {
                everything: true,
                ..HistoryInputs::default()
            }),
        );
        assert_eq!(
            rig.found(),
            ["wren hollow Wren Hollow", "wren hollow/fields -"]
        );
        rig.rebuilds_alike();
    }

    /// Rebuilds, running `between` after the first attempt's batches, and
    /// says how many attempts it took.
    fn rebuild_around(rig: &Rig, between: impl Fn()) -> usize {
        let attempts = AtomicUsize::new(0);
        rig.history()
            .project_history(
                request("history.rebuild"),
                PlayRule::CURRENT,
                |_| String::new(),
                |_, attempt, phase| {
                    attempts.fetch_max(attempt, Ordering::Relaxed);
                    if attempt == 1 && phase == Phase::AfterBatches {
                        between();
                    }
                    Ok(())
                },
            )
            .unwrap();
        attempts.load(Ordering::Relaxed)
    }

    #[test]
    fn rebuild_begins_again_after_rename_alone() {
        let (rig, _) = hooked();
        rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide"]);
        rig.ingest(vec![
            scrobble(2, "Calla Brandt", "Glasshouse", "Low Tide"),
            scrobble(1, "Wren Hollow", "Fields", "Oak"),
        ]);
        let title = || {
            rig.project(
                &["UPDATE recording SET display_title = 'Low Tide (Live)'"],
                CatalogDurableDelta::default(),
            );
        };
        assert_eq!(rebuild_around(&rig, title), 1);
        let rename = || {
            rig.project(
                &["UPDATE artist SET display_name = 'Wren Hollow'"],
                history(names(&["Calla Brandt", "Wren Hollow"])),
            );
        };
        assert_eq!(rebuild_around(&rig, rename), 2);
        assert_eq!(
            rig.found(),
            ["wren hollow Wren Hollow", "wren hollow/fields -"]
        );
        rig.rebuilds_alike();
    }

    #[test]
    fn scoped_lookups_scan_no_play() {
        let (rig, _) = hooked();
        let plans = rig
            .library
            .read(|connection| {
                let mut plans = Vec::new();
                let moved = r#"{"artists":[1],"groups":[1],"credits":[1],"releases":[1]}"#;
                for (sql, params) in [
                    (super::super::bound_plays_sql(true), vec!["[1]"]),
                    (
                        crate::history_store::SCOPED_PLAY_CANDIDATES.to_owned(),
                        vec!["[1]"],
                    ),
                    (crate::history_store::moved_repeats(true), vec!["[1]"]),
                    (super::super::NAMES_OF.to_owned(), vec![moved]),
                ] {
                    let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let params = rusqlite::params_from_iter(params);
                    let rows = statement.query_map(params, |row| row.get::<_, String>(3))?;
                    plans.push(rows.collect::<Result<Vec<_>, _>>()?.join("\n"));
                }
                Ok(plans)
            })
            .unwrap();
        // Only redirects and the lists of IDs made along the way, such as
        // the plays corrections hold, are read through; every play,
        // observation, source item and name is looked up.
        for plan in plans {
            for line in plan.lines().filter(|line| line.starts_with("SCAN ")) {
                let table = line.split_whitespace().nth(1).unwrap_or_default();
                let allowed = ["json_each", "entity_successor", "e", "t", "hit", "m"];
                assert!(
                    allowed.contains(&table) || table.starts_with("(subquery-"),
                    "{plan}"
                );
            }
        }
    }
}

#[test]
fn small_days_and_small_counts_preserve_set_and_count_semantics() {
    use super::{SmallCounts, SmallDays};

    let mut d = SmallDays::default();
    assert_eq!(d.len(), 0);
    d.insert(20_260_101);
    d.insert(20_260_101);
    assert_eq!(d.len(), 1);
    d.insert(20_260_102);
    d.insert(20_260_101);
    assert_eq!(d.len(), 2);
    d.insert(20_260_103);
    d.insert(20_260_102);
    assert_eq!(d.len(), 3);

    let mut other = SmallDays::default();
    other.insert(20_260_103);
    other.insert(20_260_104);
    d.extend(other);
    assert_eq!(d.len(), 4);

    let mut small = SmallDays::default();
    small.insert(20_260_105);
    small.extend(d);
    assert_eq!(small.len(), 5);

    let mut c = SmallCounts::<u32>::default();
    c.add(7);
    c.add(7);
    c.add(9);
    c.add(7);
    let mut got: Vec<(u32, u64)> = Vec::new();
    c.for_each(|k, n| got.push((k, n)));
    got.sort_unstable();
    assert_eq!(got, [(7, 3), (9, 1)]);
}

#[test]
fn lifetime_songs_top_k_paging_matches_full_list_across_all_orders_and_ties() {
    let rig = rig();
    rig.record(
        &["Calla Brandt"],
        "Glasshouse",
        &["Amber Drift", "Cedar Line"],
    );
    // Construct 8 songs (2 bound, 6 unbound) with deliberate ties in plays,
    // distinct days, first date, and last date across page boundaries.
    rig.ingest(vec![
        scrobble(10, "Calla Brandt", "Glasshouse", "Amber Drift"),
        scrobble(9, "Calla Brandt", "Glasshouse", "Amber Drift"),
        scrobble(10, "Calla Brandt", "Glasshouse", "Cedar Line"),
        scrobble(8, "Calla Brandt", "Glasshouse", "Cedar Line"),
        scrobble(10, "Odile Castellan", "Harbour", "Night Ferry"),
        scrobble(9, "Odile Castellan", "Harbour", "night ferry"),
        scrobble(7, "Odile Castellan", "Harbour", "Night Ferry"),
        scrobble(10, "Moss Arcade", "Tin Weather", "Bramble"),
        scrobble(8, "Moss Arcade", "Tin Weather", "Bramble"),
        scrobble(6, "Wren Hollow", "Fields", "Oak"),
        scrobble(6, "Wren Hollow", "Fields", "Elm"),
        scrobble(5, "Wren Hollow", "Fields", "Birch"),
        scrobble(4, "Sable Creek", "Cove", "Say \"Tide\""),
    ]);

    for order in [
        HeardOrder::Plays,
        HeardOrder::Days,
        HeardOrder::First,
        HeardOrder::Last,
    ] {
        let full = rig
            .history()
            .heard_songs(
                rig.listener,
                HeardListParams {
                    order: Some(order),
                    limit: Some(100),
                    ..HeardListParams::default()
                },
                rig.today(),
            )
            .unwrap();
        let dated_oracle = rig
            .history()
            .heard_songs(
                rig.listener,
                HeardListParams {
                    scope: Some(ritornel_contract::HistoryScope {
                        from_date: Some("2020-01-01".to_owned()),
                        to_date: Some("2030-01-01".to_owned()),
                        ..ritornel_contract::HistoryScope::default()
                    }),
                    order: Some(order),
                    limit: Some(100),
                    ..HeardListParams::default()
                },
                rig.today(),
            )
            .unwrap();
        assert_eq!(
            full.songs, dated_oracle.songs,
            "lifetime and inclusive dated history.songs must match (order={order:?})"
        );
        assert_eq!(full.total, 8, "order={order:?}");
        assert_eq!(full.songs.len(), 8);

        for offset in 0..=9 {
            assert!(
                matches!(
                    rig.history().heard_songs(
                        rig.listener,
                        HeardListParams {
                            order: Some(order),
                            offset: Some(offset),
                            limit: Some(0),
                            ..HeardListParams::default()
                        },
                        rig.today(),
                    ),
                    Err(crate::Error::Invalid(_))
                ),
                "history.songs must refuse limit: 0 (order={order:?} offset={offset})"
            );
            for limit in [1, 2, 3, 5] {
                let paged = rig
                    .history()
                    .heard_songs(
                        rig.listener,
                        HeardListParams {
                            order: Some(order),
                            offset: Some(offset),
                            limit: Some(limit),
                            ..HeardListParams::default()
                        },
                        rig.today(),
                    )
                    .unwrap();
                assert_eq!(
                    paged.total, full.total,
                    "order={order:?} o={offset} l={limit}"
                );
                let start = (offset as usize).min(full.songs.len());
                let end = (start + limit as usize).min(full.songs.len());
                assert_eq!(
                    paged.songs,
                    full.songs[start..end],
                    "order={order:?} offset={offset} limit={limit}"
                );
            }
        }
    }
}

#[test]
fn lifetime_songs_handles_observation_fallback_duets_and_merged_recordings() {
    let rig = rig();
    rig.record(&["Calla Brandt"], "Glasshouse", &["Low Tide", "Merged Cut"]);
    rig.ingest(vec![
        scrobble(5, "Calla Brandt", "Glasshouse", "Low Tide"),
        scrobble(4, "Calla Brandt", "Glasshouse", "Merged Cut"),
        scrobble(3, "Alpha Duo", "Split EP", "Joint Track"),
        scrobble(2, "Beta Solo", "Split EP", "Joint Track"),
    ]);

    // 1. Add Beta as secondary artist on Alpha's unbound play (higher pa.id)
    //    so lifetime `SONGS_UNBOUND_ALL` must keep Alpha as primary.
    // 2. Insert an unbound play with source_item_id = NULL whose primary
    //    observation is a stream_import, exercising `SONGS_OBS_BY_PLAY`.
    // 3. Merge "Merged Cut" into "Low Tide" via entity_successor so
    //    `load_entity_successors` folds both plays under one canonical song.
    rig.library
        .write(
            request("test.songs_edges").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let (c, rev) = (write.connection(), write.rev());
                let lid: i64 = c.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let ep: i64 =
                    c.query_row("SELECT id FROM history_endpoint LIMIT 1", [], |r| r.get(0))?;
                let alpha_pe: i64 = c.query_row(
                    "SELECT pa.play_event_id FROM play_event_artist pa
                     JOIN heard_artist h ON h.id = pa.heard_artist_id
                     WHERE h.name_key = 'alpha duo'",
                    [],
                    |r| r.get(0),
                )?;
                let beta_ha: i64 = c.query_row(
                    "SELECT id FROM heard_artist WHERE name_key = 'beta solo'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20261112, ?4, ?5)",
                    (beta_ha, alpha_pe, lid, T0 - 3 * DAY, rev),
                )?;

                let obs_uuid = write.new_id()?;
                c.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, listener_id, external_key, kind,
                        record_version, record, captured_at_ms, received_at_ms, zone_basis,
                        played_at_ms, ingested_at_revision, rev)
                     VALUES (?1, ?2, ?3, X'AABBCC', 'stream_import', 1,
                             '{\"artist\":\"Beta Solo\",\"title\":\"Fallback Stream\"}',
                             ?4, ?4, 'none', ?4, ?5, ?5)",
                    (obs_uuid.as_bytes(), ep, lid, T0 - DAY, rev),
                )?;
                let obs_id = c.last_insert_rowid();
                let play_uuid = write.new_id()?;
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, source_item_id, event_at_ms, local_date_ymd,
                        local_hour, local_dow, time_anchor, clock_basis, zone_basis,
                        calendar_basis, evidence_class, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, NULL, ?3, 20261114, 12, 6, 'end', 'source_utc', 'assumed',
                             'zone', 'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 0, ?4)",
                    (play_uuid.as_bytes(), lid, T0 - DAY, rev),
                )?;
                let pe_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_observation (play_event_id, observation_id, role, rev)
                     VALUES (?1, ?2, 'primary', ?3)",
                    (pe_id, obs_id, rev),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20261114, ?4, ?5)",
                    (beta_ha, pe_id, lid, T0 - DAY, rev),
                )?;

                let low_tide: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Low Tide'",
                    [],
                    |r| r.get(0),
                )?;
                let merged_cut: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Merged Cut'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (merged_cut, low_tide, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let songs = rig
        .history()
        .heard_songs(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    let dated = rig
        .history()
        .heard_songs(
            rig.listener,
            HeardListParams {
                scope: Some(ritornel_contract::HistoryScope {
                    from_date: Some("2020-01-01".to_owned()),
                    to_date: Some("2030-01-01".to_owned()),
                    ..ritornel_contract::HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(songs.songs, dated.songs);

    let beta_scoped = rig
        .history()
        .heard_songs(
            rig.listener,
            HeardListParams {
                scope: Some(ritornel_contract::HistoryScope {
                    subject: Some(ritornel_contract::HistorySubject::artist_key(
                        "beta solo".to_owned(),
                    )),
                    ..ritornel_contract::HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    let beta_summary: Vec<(&str, &str, u64)> = beta_scoped
        .songs
        .iter()
        .map(|s| {
            let key = match &s.subject {
                ritornel_contract::HistorySubject::Song {
                    artist_key: Some(k),
                    ..
                } => k.as_str(),
                other => panic!("expected unbound song subject: {other:?}"),
            };
            (key, s.title.as_str(), s.heard.plays)
        })
        .collect();
    assert_eq!(
        beta_summary,
        [
            ("beta solo", "Fallback Stream", 1),
            ("alpha duo", "Joint Track", 1),
            ("beta solo", "Joint Track", 1),
        ]
    );

    let summary: Vec<(&str, &str, u64)> = songs
        .songs
        .iter()
        .map(|s| (s.artist_name.as_str(), s.title.as_str(), s.heard.plays))
        .collect();
    assert_eq!(
        summary,
        [
            ("Calla Brandt", "Low Tide", 2),
            ("Beta Solo", "Fallback Stream", 1),
            ("Alpha Duo", "Joint Track", 1),
            ("Beta Solo", "Joint Track", 1),
        ]
    );
}

#[test]
fn songs_preserves_namesake_artist_identity_and_malformed_subject_fallback() {
    let rig = rig();
    rig.record(&["Moss Arcade"], "Tin Weather", &["Paper Kites"]);
    rig.record(&["Moss Arcade"], "Second Tide", &["Salt Road"]);

    // Play a bound song from each namesake so both library artists have
    // heard_artist rows sharing the "moss arcade" key, plus an unmatched
    // scrobble credited to "MOSS ARCADE" and one malformed scrobble_subject.
    rig.ingest(vec![
        scrobble(5, "Moss Arcade", "Tin Weather", "Paper Kites"),
        scrobble(4, "Moss Arcade", "Second Tide", "Salt Road"),
        scrobble(3, "MOSS ARCADE", "Elsewhere", "Ambiguous Song"),
        scrobble(2, "Wren Hollow", "Fields", "Recovered Cut"),
    ]);

    rig.library
        .write(
            request("test.namesake_unbound")
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let (c, rev) = (write.connection(), write.rev());
                let lid: i64 = c.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let ep: i64 =
                    c.query_row("SELECT id FROM history_endpoint LIMIT 1", [], |r| r.get(0))?;
                let mut stmt = c.prepare(
                    "SELECT h.id
                     FROM heard_artist h
                     JOIN artist a ON a.id = h.artist_id
                     WHERE a.display_name = 'Moss Arcade'
                     ORDER BY h.id",
                )?;
                let namesakes: Vec<i64> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                assert_eq!(namesakes.len(), 2);
                let second_ha_id = namesakes[1];

                // Insert an unbound play linked explicitly to the SECOND
                // namesake's library heard_artist row.
                let obs_uuid = write.new_id()?;
                c.execute(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, listener_id, external_key, kind,
                        record_version, record, captured_at_ms, received_at_ms, zone_basis,
                        played_at_ms, ingested_at_revision, rev)
                     VALUES (?1, ?2, ?3, X'DDEEFF', 'stream_import', 1,
                             '{\"artist\":\"Moss Arcade\",\"title\":\"Second Solo\"}',
                             ?4, ?4, 'none', ?4, ?5, ?5)",
                    (obs_uuid.as_bytes(), ep, lid, T0 - DAY, rev),
                )?;
                let obs_id = c.last_insert_rowid();
                let play_uuid = write.new_id()?;
                c.execute(
                    "INSERT INTO play_event
                       (public_uuid, listener_id, source_item_id, event_at_ms, local_date_ymd,
                        local_hour, local_dow, time_anchor, clock_basis, zone_basis,
                        calendar_basis, evidence_class, outcome, counts, count_basis,
                        play_rule_version, grouper_version, excluded, is_ours, rev)
                     VALUES (?1, ?2, NULL, ?3, 20261114, 12, 6, 'end', 'source_utc', 'assumed',
                             'zone', 'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 0, ?4)",
                    (play_uuid.as_bytes(), lid, T0 - DAY, rev),
                )?;
                let pe_id = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO play_event_observation (play_event_id, observation_id, role, rev)
                     VALUES (?1, ?2, 'primary', ?3)",
                    (pe_id, obs_id, rev),
                )?;
                c.execute(
                    "INSERT INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted,
                        local_date_ymd, event_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1, 20261114, ?4, ?5)",
                    (second_ha_id, pe_id, lid, T0 - DAY, rev),
                )?;

                // Corrupt one scrobble_subject provider_key to ensure lifetime
                // reads fall back to SONGS_OBS_BY_PLAY rather than dropping it.
                c.execute(
                    "UPDATE source_item
                     SET provider_key = 'not-json'
                     WHERE item_kind = 'scrobble_subject'
                       AND provider_key LIKE '%Recovered Cut%'",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let second_artist_id: ritornel_contract::ArtistId = rig
        .library
        .read(|c| {
            let uuid: [u8; 16] = c.query_row(
                "SELECT a.public_uuid
                 FROM heard_artist h
                 JOIN artist a ON a.id = h.artist_id
                 WHERE a.display_name = 'Moss Arcade'
                 ORDER BY h.id
                 LIMIT 1 OFFSET 1",
                [],
                |r| r.get(0),
            )?;
            Ok(Id::from_bytes(uuid).into())
        })
        .unwrap();

    // Verify UnboundNamed actually borrows unescaped JSON titles without allocating.
    let parsed: super::UnboundNamed<'_> =
        serde_json::from_str(r#"{"artist":"A","title":"Plain Title"}"#).unwrap();
    assert!(matches!(
        parsed.title.as_ref().map(|b| &b.0),
        Some(std::borrow::Cow::Borrowed("Plain Title"))
    ));

    let lifetime = rig
        .history()
        .heard_songs(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    let dated = rig
        .history()
        .heard_songs(
            rig.listener,
            HeardListParams {
                scope: Some(ritornel_contract::HistoryScope {
                    from_date: Some("2020-01-01".to_owned()),
                    to_date: Some("2030-01-01".to_owned()),
                    ..ritornel_contract::HistoryScope::default()
                }),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(lifetime.songs, dated.songs);

    for (label, list) in [("lifetime", &lifetime.songs), ("dated", &dated.songs)] {
        let ambiguous = list
            .iter()
            .find(|s| s.title == "Ambiguous Song")
            .unwrap_or_else(|| panic!("{label}: missing Ambiguous Song: {list:?}"));
        assert_eq!(
            ambiguous.artist_subject,
            Some(ritornel_contract::HistorySubject::artist_key(
                "moss arcade".to_owned()
            )),
            "{label}: {ambiguous:?}"
        );
        assert_eq!(
            ambiguous.artist_name, "MOSS ARCADE",
            "{label}: {ambiguous:?}"
        );

        let second_solo = list
            .iter()
            .find(|s| s.title == "Second Solo")
            .unwrap_or_else(|| panic!("{label}: missing Second Solo: {list:?}"));
        assert_eq!(
            second_solo.artist_subject,
            Some(ritornel_contract::HistorySubject::artist_id(
                second_artist_id
            )),
            "{label}: {second_solo:?}"
        );
        assert_eq!(
            second_solo.artist_name, "Moss Arcade",
            "{label}: {second_solo:?}"
        );

        assert!(
            list.iter().any(|s| s.title == "Recovered Cut"),
            "{label}: malformed subject key should fall back to observation: {list:?}"
        );
    }
}

#[test]
fn history_stream_order_is_deterministic_for_tied_namesakes_across_33_calls() {
    let rig = rig();
    rig.record(&["Moss Arcade"], "Night Drives", &["Low Tide"]);
    rig.record(&["Moss Arcade"], "Glasshouse", &["First Light"]);
    let mut records = vec![
        scrobble(3, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(2, "Moss Arcade", "Glasshouse", "First Light"),
    ];
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.source_key = format!("stream-tie-{idx}").into_bytes();
    }
    rig.ingest(records);

    let first = rig
        .history()
        .history_stream(rig.listener, rig.today())
        .unwrap();
    assert_eq!(first.artist_refs.as_ref().map(Vec::len), Some(2));
    for call in 1..33 {
        let again = rig
            .history()
            .history_stream(rig.listener, rig.today())
            .unwrap();
        assert_eq!(
            again.artist_refs, first.artist_refs,
            "artist_refs changed on call {call}"
        );
        assert_eq!(again.layers, first.layers, "layers changed on call {call}");
    }
}

#[test]
fn dangling_release_group_album_is_skipped_before_total_and_paging() {
    struct TempDb(std::path::PathBuf);
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }
    let db_path = TempDb(
        std::env::temp_dir().join(format!("ritornel-dangling-rg-{}.db", std::process::id())),
    );
    let _ = std::fs::remove_file(&db_path.0);
    let clock = Arc::new(FixedClock::at(T0));
    let entropy = Arc::new(CountingEntropy::default());
    let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
    let (server, _) = servers.ensure_identity("desk").unwrap();
    let (library, _) = LibraryStore::create(
        &db_path.0,
        &server,
        request("library.create"),
        |_| String::new(),
        clock,
        entropy,
    )
    .unwrap();
    let account = crate::History::new(&library)
        .ensure_service_account("lastfm", "someone", None)
        .unwrap();
    let listener = library
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM listener LIMIT 1", [], |row| {
                    Ok(Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    crate::History::new(&library)
        .set_zone_periods(
            request("history.setTimeZones"),
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "Europe/London".to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |_| String::new(),
        )
        .unwrap();
    let rig = Rig {
        library,
        account,
        listener,
    };

    rig.record(&["Moss Arcade"], "Night Drives", &["Low Tide"]);
    rig.record(&["Calla Brandt"], "Glasshouse", &["First Light"]);
    rig.record(&["Vesper Bell"], "Still Water", &["Drift"]);
    let mut records = vec![
        scrobble(5, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(4, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(3, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(5, "Calla Brandt", "Glasshouse", "First Light"),
        scrobble(4, "Calla Brandt", "Glasshouse", "First Light"),
        scrobble(3, "Vesper Bell", "Still Water", "Drift"),
    ];
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.source_key = format!("dangling-rg-{idx}").into_bytes();
    }
    rig.ingest(records);

    // Imitate older derived-catalog rows removed with foreign keys off:
    // delete the highest-played release_group row on a separate connection
    // outside a transaction while heard_album still references it.
    {
        let raw = rusqlite::Connection::open(&db_path.0).unwrap();
        raw.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM release_group WHERE id IN (
               SELECT release_group_id FROM release WHERE display_title = 'Night Drives'
             );
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
    }

    let all = rig
        .history()
        .heard_albums(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(all.total, 2);
    assert_eq!(all.albums.len(), 2);
    assert_eq!(all.albums[0].name, "Glasshouse");
    assert_eq!(all.albums[1].name, "Still Water");

    // Verify limit=1 paging at offsets 0, 1, 2 never drops rows or shifts offsets.
    let p0 = rig
        .history()
        .heard_albums(
            rig.listener,
            HeardListParams {
                limit: Some(1),
                offset: Some(0),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(p0.total, 2);
    assert_eq!(p0.albums.len(), 1);
    assert_eq!(p0.albums[0].name, "Glasshouse");

    let p1 = rig
        .history()
        .heard_albums(
            rig.listener,
            HeardListParams {
                limit: Some(1),
                offset: Some(1),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(p1.total, 2);
    assert_eq!(p1.albums.len(), 1);
    assert_eq!(p1.albums[0].name, "Still Water");

    let p2 = rig
        .history()
        .heard_albums(
            rig.listener,
            HeardListParams {
                limit: Some(1),
                offset: Some(2),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(p2.total, 2);
    assert!(p2.albums.is_empty());

    // Scoped path agrees identically.
    let wide = ritornel_contract::HistoryScope {
        from_date: Some("2020-01-01".to_owned()),
        to_date: Some("2030-01-01".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let scoped = rig
        .history()
        .heard_albums(
            rig.listener,
            HeardListParams {
                scope: Some(wide),
                ..HeardListParams::default()
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(scoped, all);
}

#[test]
fn non_adjacent_merged_plays_on_same_day_deduplicate_across_artists_albums_and_songs() {
    let rig = rig();
    rig.record(&["Moss Arcade"], "Night Drives", &["Low Tide"]);
    rig.record(&["Moss Archive"], "Night Drives Alt", &["Low Tide Alt"]);
    // Two plays on day -5 and two on day -3, interleaved across the two
    // catalog entities that are then merged so plays on the same local date
    // arrive non-adjacent across distinct heard_artist / heard_album /
    // recording rows.
    let mut records = vec![
        scrobble(5, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(3, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(5, "Moss Archive", "Night Drives Alt", "Low Tide Alt"),
        scrobble(3, "Moss Archive", "Night Drives Alt", "Low Tide Alt"),
    ];
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.played_at_ms += (idx as i64) * 60_000;
        rec.source_key = format!("merged-dedup-{idx}").into_bytes();
    }
    rig.ingest(records);

    rig.library
        .write(
            WriteRequest {
                method: "test.merge_all_three",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let rev = write.rev();
                let c = write.connection();
                let a_keep: i64 = c.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Moss Arcade'",
                    [],
                    |r| r.get(0),
                )?;
                let a_old: i64 = c.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Moss Archive'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (a_old, a_keep, rev),
                )?;
                let g_keep: i64 = c.query_row(
                    "SELECT release_group_id FROM release WHERE display_title = 'Night Drives'",
                    [],
                    |r| r.get(0),
                )?;
                let g_old: i64 = c.query_row(
                    "SELECT release_group_id FROM release WHERE display_title = 'Night Drives Alt'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'release_group', ?2, ?3)",
                    (g_old, g_keep, rev),
                )?;
                let r_keep: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Low Tide'",
                    [],
                    |r| r.get(0),
                )?;
                let r_old: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Low Tide Alt'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (r_old, r_keep, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let artists = rig
        .history()
        .heard_artists(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(artists.artists.len(), 1);
    assert_eq!(artists.artists[0].heard.plays, 4);
    assert_eq!(artists.artists[0].heard.days, Some(2));

    let albums = rig
        .history()
        .heard_albums(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(albums.albums.len(), 1);
    assert_eq!(albums.albums[0].heard.plays, 4);
    assert_eq!(albums.albums[0].heard.days, Some(2));

    let songs = rig
        .history()
        .heard_songs(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(songs.songs.len(), 1);
    assert_eq!(songs.songs[0].heard.plays, 4);
    assert_eq!(songs.songs[0].heard.days, Some(2));
}

#[test]
fn span_day_masks_preserve_1st_28th_29th_30th_and_31st_across_leap_and_non_leap_years() {
    let rig = rig();
    // Dates in UTC (matching Rig's UTC zone period):
    // - 2024-01 (31 days): 1, 28, 29, 30, 31 -> 5 distinct days
    // - 2024-02 (leap, 29 days): 1, 28, 29 -> 3 distinct days
    // - 2024-04 (30 days): 1, 28, 29, 30 -> 4 distinct days
    // - 2025-02 (non-leap, 28 days): 1, 28 -> 2 distinct days
    let dates = [
        (2024, 1, 1),
        (2024, 1, 28),
        (2024, 1, 29),
        (2024, 1, 30),
        (2024, 1, 31),
        (2024, 1, 31), // duplicate on the 31st must still count as 1 day
        (2024, 2, 1),
        (2024, 2, 28),
        (2024, 2, 29),
        (2024, 4, 1),
        (2024, 4, 28),
        (2024, 4, 29),
        (2024, 4, 30),
        (2025, 2, 1),
        (2025, 2, 28),
    ];
    let mut records = Vec::new();
    for (idx, &(y, m, d)) in dates.iter().enumerate() {
        let ts = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(y, m, d).at(14, (idx % 60) as i8, 0, 0))
            .unwrap()
            .as_millisecond();
        let mut rec = scrobble(1, "Calendar Echo", "Months", "Edge Day");
        rec.played_at_ms = ts;
        rec.source_key = format!("day-mask-{idx}").into_bytes();
        records.push(rec);
    }
    rig.ingest(records);

    let month_span = rig
        .history()
        .history_span(
            rig.listener,
            ritornel_contract::HistorySpanParams {
                scope: None,
                by: ritornel_contract::SpanGranularity::Month,
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            rig.today(),
        )
        .unwrap();
    let month_days: Vec<(&str, u64, u64)> = month_span
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays, b.days))
        .collect();
    assert_eq!(
        month_days,
        [
            ("2024-01", 6, 5),
            ("2024-02", 3, 3),
            ("2024-04", 4, 4),
            ("2025-02", 2, 2),
        ]
    );
    assert_eq!(month_span.days, 14);

    let year_span = rig
        .history()
        .history_span(
            rig.listener,
            ritornel_contract::HistorySpanParams {
                scope: None,
                by: ritornel_contract::SpanGranularity::Year,
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            rig.today(),
        )
        .unwrap();
    let year_days: Vec<(&str, u64, u64)> = year_span
        .buckets
        .iter()
        .map(|b| (b.period.as_str(), b.plays, b.days))
        .collect();
    assert_eq!(year_days, [("2024", 13, 12), ("2025", 2, 2)]);
    assert_eq!(year_span.days, 14);

    let day_span = rig
        .history()
        .history_span(
            rig.listener,
            ritornel_contract::HistorySpanParams {
                scope: Some(ritornel_contract::HistoryScope {
                    from_date: Some("2024-01-01".to_owned()),
                    to_date: Some("2024-12-31".to_owned()),
                    ..ritornel_contract::HistoryScope::default()
                }),
                by: ritornel_contract::SpanGranularity::Day,
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(day_span.buckets.len(), 12);
    assert!(day_span.buckets.iter().all(|b| b.days == 1));
    assert_eq!(day_span.days, 12);

    let hour_span = rig
        .history()
        .history_span(
            rig.listener,
            ritornel_contract::HistorySpanParams {
                scope: None,
                by: ritornel_contract::SpanGranularity::Hour,
                top_kind: None,
                top_limit: None,
                layers: None,
            },
            rig.today(),
        )
        .unwrap();
    // 14:00 UTC lands in one local hour in winter and one in DST (or one in
    // UTC), so summing across hour buckets equals all 15 plays and 14 days.
    assert_eq!(hour_span.buckets.iter().map(|b| b.plays).sum::<u64>(), 15);
    assert_eq!(hour_span.buckets.iter().map(|b| b.days).sum::<u64>(), 14);
    assert_eq!(hour_span.days, 14);
}

#[test]
fn all_time_sorted_lists_and_two_pass_songs_match_date_filtered_across_orders_and_merges() {
    let rig = rig();
    rig.record(&["Moss Arcade"], "Night Drives", &["Low Tide"]);
    rig.record(&["Moss Arcade"], "Twin Echo", &["Twin Cut"]);
    rig.record(&["Calla Brandt"], "Glasshouse", &["First Light"]);
    rig.record(&["Calla Old"], "Glasshouse Old", &["First Light Old"]);
    rig.record(&["Alpha Duet", "Beta Duet"], "Split Sky", &["Shared Song"]);
    // Bound plays, namesake artists, successor merges, a duet, an excluded
    // play, a future-dated play, and tied unbound artists/albums/songs.
    let mut records = vec![
        scrobble(5, "Moss Arcade", "Night Drives", "Low Tide"),
        scrobble(5, "Moss Arcade", "Twin Echo", "Twin Cut"),
        scrobble(5, "Moss Arcade", "Night Drives", "Unowned Cut"),
        scrobble(4, "Moss Arcade", "Night Drives", "Unowned Cut"),
        scrobble(3, "Moss Arcade", "Night Drives", "unowned cut"),
        scrobble(4, "Calla Brandt", "Glasshouse", "First Light"),
        scrobble(2, "Calla Brandt", "Glasshouse", "First Light"),
        scrobble(4, "Calla Old", "Glasshouse Old", "First Light Old"),
        scrobble(3, "Alpha Duet & Beta Duet", "Split Sky", "Shared Song"),
        scrobble(5, "Vesper Bell", "Still Water", "Drift"),
        scrobble(4, "Vesper Bell", "Still Water", "Drift"),
        scrobble(5, "Alder Finch", "Still Water", "Drift"),
        scrobble(4, "Alder Finch", "Still Water", "Drift"),
        scrobble(2, "Alder Finch", "Other Side", "Drift"),
        scrobble(2, "Excluded Act", "Excluded LP", "Skip Me"),
        scrobble(-3, "Future Act", "Tomorrow LP", "Ahead"),
    ];
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.played_at_ms += (idx as i64) * 60_000;
        rec.source_key = format!("all-time-parity-{idx}").into_bytes();
    }
    rig.ingest(records);

    // Merge Calla Old -> Calla Brandt (artist, release_group, recording) and
    // exclude the "Excluded Act" play.
    rig.library
        .write(
            WriteRequest {
                method: "test.parity_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let rev = write.rev();
                let c = write.connection();
                let a_keep: i64 = c.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Calla Brandt'",
                    [],
                    |r| r.get(0),
                )?;
                let a_old: i64 = c.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Calla Old'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'artist', ?2, ?3)",
                    (a_old, a_keep, rev),
                )?;
                let g_keep: i64 = c.query_row(
                    "SELECT release_group_id FROM release WHERE display_title = 'Glasshouse'",
                    [],
                    |r| r.get(0),
                )?;
                let g_old: i64 = c.query_row(
                    "SELECT release_group_id FROM release WHERE display_title = 'Glasshouse Old'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'release_group', ?2, ?3)",
                    (g_old, g_keep, rev),
                )?;
                let r_keep: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'First Light'",
                    [],
                    |r| r.get(0),
                )?;
                let r_old: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'First Light Old'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (r_old, r_keep, rev),
                )?;
                c.execute(
                    "UPDATE play_event SET excluded = 1
                     WHERE id IN (
                       SELECT pe.id FROM play_event pe
                       JOIN play_event_artist pa ON pa.play_event_id = pe.id
                       JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                       WHERE ha.name = 'Excluded Act'
                     )",
                    [],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE excluded = 1)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    // Verify `history.stream` excludes Excluded Act and Future Act and stays
    // deterministic across repeated reads.
    let stream = rig
        .history()
        .history_stream(rig.listener, rig.today())
        .unwrap();
    assert!(!stream.artists.iter().any(|n| n == "Excluded Act"));
    assert!(!stream.artists.iter().any(|n| n == "Future Act"));
    assert_eq!(
        stream,
        rig.history()
            .history_stream(rig.listener, rig.today())
            .unwrap()
    );

    // Note: "Future Act" has a play stamped after `today` (undated in all-time
    // lists, omitted in date-filtered lists). Drop it from the wide-range
    // comparison by testing both that all-time includes it as undated (days=0)
    // and that every dated entity agrees between all-time and wide-range.
    let all_artists = rig
        .history()
        .heard_artists(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    let future_row = all_artists
        .artists
        .iter()
        .find(|a| a.name == "Future Act")
        .expect("future play stays in all-time total");
    assert_eq!(future_row.heard.plays, 1);
    assert_eq!(future_row.heard.days, Some(0));
    assert!(future_row.heard.first_played_date.is_none());
    assert!(!all_artists.artists.iter().any(|a| a.name == "Excluded Act"));

    // Remove the future play now so all-time vs wide-range lists match 1:1
    // across every order, limit, and offset.
    let now_ms = rig.today().now_ms;
    rig.library
        .write(
            WriteRequest {
                method: "test.drop_future",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let c = write.connection();
                c.execute(
                    "UPDATE play_event SET excluded = 1 WHERE event_at_ms > ?1",
                    [now_ms],
                )?;
                c.execute(
                    "UPDATE play_event_artist SET counted = 0
                     WHERE play_event_id IN (SELECT id FROM play_event WHERE excluded = 1)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let wide = ritornel_contract::HistoryScope {
        from_date: Some("2020-01-01".to_owned()),
        to_date: Some("2030-01-01".to_owned()),
        ..ritornel_contract::HistoryScope::default()
    };
    let orders = [
        ritornel_contract::HeardOrder::Plays,
        ritornel_contract::HeardOrder::Days,
        ritornel_contract::HeardOrder::First,
        ritornel_contract::HeardOrder::Last,
    ];
    for order in orders {
        for limit in [1, 2, 3, 6] {
            for offset in [0, 1, 2] {
                let all_params = HeardListParams {
                    scope: None,
                    order: Some(order),
                    offset: Some(offset),
                    limit: Some(limit),
                    ..HeardListParams::default()
                };
                let dated_params = HeardListParams {
                    scope: Some(wide.clone()),
                    order: Some(order),
                    offset: Some(offset),
                    limit: Some(limit),
                    ..HeardListParams::default()
                };
                assert_eq!(
                    rig.history()
                        .heard_artists(rig.listener, all_params.clone(), rig.today())
                        .unwrap(),
                    rig.history()
                        .heard_artists(rig.listener, dated_params.clone(), rig.today())
                        .unwrap(),
                    "artists mismatch order={order:?} offset={offset} limit={limit}"
                );
                assert_eq!(
                    rig.history()
                        .heard_albums(rig.listener, all_params.clone(), rig.today())
                        .unwrap(),
                    rig.history()
                        .heard_albums(rig.listener, dated_params.clone(), rig.today())
                        .unwrap(),
                    "albums mismatch order={order:?} offset={offset} limit={limit}"
                );
                assert_eq!(
                    rig.history()
                        .heard_songs(rig.listener, all_params, rig.today())
                        .unwrap(),
                    rig.history()
                        .heard_songs(rig.listener, dated_params, rig.today())
                        .unwrap(),
                    "songs mismatch order={order:?} offset={offset} limit={limit}"
                );
            }
        }
    }
    // Check all-time span fast paths against wide-range span across all
    // unbounded granularities and `topKind: Artists`.
    for by in [
        ritornel_contract::SpanGranularity::Year,
        ritornel_contract::SpanGranularity::Month,
        ritornel_contract::SpanGranularity::Hour,
    ] {
        let all = rig
            .history()
            .history_span(
                rig.listener,
                ritornel_contract::HistorySpanParams {
                    scope: None,
                    by,
                    top_kind: None,
                    top_limit: None,
                    layers: None,
                },
                rig.today(),
            )
            .unwrap();
        let dated = rig
            .history()
            .history_span(
                rig.listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(wide.clone()),
                    by,
                    top_kind: None,
                    top_limit: None,
                    layers: None,
                },
                rig.today(),
            )
            .unwrap();
        assert_eq!(all, dated, "span mismatch by={by:?}");
    }
    for by in [
        ritornel_contract::SpanGranularity::Year,
        ritornel_contract::SpanGranularity::Hour,
    ] {
        let all = rig
            .history()
            .history_span(
                rig.listener,
                ritornel_contract::HistorySpanParams {
                    scope: None,
                    by,
                    top_kind: Some(ritornel_contract::SpanTopKind::Artists),
                    top_limit: Some(3),
                    layers: None,
                },
                rig.today(),
            )
            .unwrap();
        let dated = rig
            .history()
            .history_span(
                rig.listener,
                ritornel_contract::HistorySpanParams {
                    scope: Some(wide.clone()),
                    by,
                    top_kind: Some(ritornel_contract::SpanTopKind::Artists),
                    top_limit: Some(3),
                    layers: None,
                },
                rig.today(),
            )
            .unwrap();
        assert_eq!(all, dated, "span top artists mismatch by={by:?}");
    }
}

#[test]
fn single_row_same_day_plays_deduplicate_for_artists_and_albums() {
    let rig = rig();
    // Single heard_artist and single heard_album row (no merge) with 3 plays on
    // the same day and 1 play on another day -> exercises `stream_sorted_tallies`'s
    // single-row `local_date != prev_date` register directly.
    let mut records = vec![
        scrobble(5, "Single Row Band", "Single Row LP", "Track One"),
        scrobble(5, "Single Row Band", "Single Row LP", "Track Two"),
        scrobble(5, "Single Row Band", "Single Row LP", "Track Three"),
        scrobble(2, "Single Row Band", "Single Row LP", "Track One"),
    ];
    for (idx, rec) in records.iter_mut().enumerate() {
        rec.played_at_ms += (idx as i64) * 60_000;
        rec.source_key = format!("single-row-dedup-{idx}").into_bytes();
    }
    rig.ingest(records);

    let artists = rig
        .history()
        .heard_artists(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(artists.artists.len(), 1);
    assert_eq!(artists.artists[0].heard.plays, 4);
    assert_eq!(artists.artists[0].heard.days, Some(2));

    let albums = rig
        .history()
        .heard_albums(rig.listener, HeardListParams::default(), rig.today())
        .unwrap();
    assert_eq!(albums.albums.len(), 1);
    assert_eq!(albums.albums[0].heard.plays, 4);
    assert_eq!(albums.albums[0].heard.days, Some(2));
}

#[test]
fn calendar_years_leap_day_boundaries_and_only_then_minimum() {
    use super::{LifetimeStats, add_calendar_years, matches_heard_filter};
    use ritornel_contract::HeardFilter;

    // Exact calendar-year addition across leap days in both directions.
    assert_eq!(add_calendar_years(20240228, 1), Some(20250228));
    assert_eq!(add_calendar_years(20240229, 1), Some(20250228));
    assert_eq!(add_calendar_years(20230228, 1), Some(20240228));
    assert_eq!(add_calendar_years(20200229, 5), Some(20250228));

    let now = 2_000_000_000_000i64;
    let stats_of = |dates: &[i64], from: Option<i64>, to: Option<i64>| {
        let mut lt = LifetimeStats::default();
        for &d in dates {
            lt.add_play_raw(Some(now - 1_000), Some(d), from, to, now);
        }
        lt
    };

    let bounds = super::filter_bounds::FilterBoundsLoaded::for_unit_test();

    // came_back leap-day boundaries:
    // 2024-02-28 -> 2025-02-27 is NOT a calendar year; -> 2025-02-28 IS.
    assert!(!matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20240228, 20250227], Some(20250101), Some(20251231)),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20240228, 20250228], Some(20250101), Some(20251231)),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
    // 2024-02-29 -> 2025-02-27 is NOT a calendar year; -> 2025-02-28 IS.
    assert!(!matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20240229, 20250227], Some(20250101), Some(20251231)),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20240229, 20250228], Some(20250101), Some(20251231)),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
    // Non-leap -> leap: 2023-02-28 -> 2024-02-27 is NOT; -> 2024-02-28 IS.
    assert!(!matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20230228, 20240227], Some(20240101), Some(20241231)),
        Some(20240101),
        Some(20241231),
        20261115,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::CameBack,
        &stats_of(&[20230228, 20240228], Some(20240101), Some(20241231)),
        Some(20240101),
        Some(20241231),
        20261115,
        bounds,
    ));

    // gone_quiet exact 5-calendar-year boundary across 2020-02-29 and 2021-11-15.
    assert!(!matches_heard_filter(
        HeardFilter::GoneQuiet,
        &stats_of(&[20200229], None, None),
        None,
        None,
        20250227,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::GoneQuiet,
        &stats_of(&[20200229], None, None),
        None,
        None,
        20250228,
        bounds,
    ));
    assert!(!matches_heard_filter(
        HeardFilter::GoneQuiet,
        &stats_of(&[20211116], None, None),
        None,
        None,
        20261115,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::GoneQuiet,
        &stats_of(&[20211115], None, None),
        None,
        None,
        20261115,
        bounds,
    ));

    // only_then exact minimum (2 fails, 3 passes).
    assert!(!matches_heard_filter(
        HeardFilter::OnlyThen,
        &stats_of(&[20250501, 20250502], Some(20250101), Some(20251231)),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
    assert!(matches_heard_filter(
        HeardFilter::OnlyThen,
        &stats_of(
            &[20250501, 20250502, 20250503],
            Some(20250101),
            Some(20251231),
        ),
        Some(20250101),
        Some(20251231),
        20261115,
        bounds,
    ));
}

#[test]
fn filter_interval_rule_straddling_non_straddling_and_future_unit() {
    use super::{LifetimeStats, matches_heard_filter};
    use ritornel_contract::HeardFilter;
    use ritornel_domain::history::start_of_day_ms;

    let utc = |ymd: i64, hour: i64| start_of_day_ms(ymd, "UTC").unwrap() + hour * 3_600_000;
    let now = utc(20261115, 12);
    let from = Some(20250101);
    let to = Some(20251231);
    let bounds = super::filter_bounds::FilterBoundsLoaded::for_unit_test();

    // 1. `new`: zoneless starting on/after fromDate passes; straddling fromDate fails.
    let mut new_ok = LifetimeStats::default();
    new_ok.add_play_raw(Some(utc(20250601, 12)), Some(20250601), from, to, now);
    new_ok.add_play_raw(Some(utc(20250103, 0)), None, from, to, now); // lo = 2025-01-01
    assert!(matches_heard_filter(
        HeardFilter::New,
        &new_ok,
        from,
        to,
        20261115,
        bounds,
    ));

    let mut new_straddle = LifetimeStats::default();
    new_straddle.add_play_raw(Some(utc(20250601, 12)), Some(20250601), from, to, now);
    new_straddle.add_play_raw(Some(utc(20250102, 1)), None, from, to, now); // lo = 2024-12-31
    assert!(!matches_heard_filter(
        HeardFilter::New,
        &new_straddle,
        from,
        to,
        20261115,
        bounds,
    ));

    // 2. `only_then`: 2 dated + 1 zoneless strictly inside passes; straddling toDate fails.
    let mut only_ok = LifetimeStats::default();
    only_ok.add_play_raw(Some(utc(20250301, 12)), Some(20250301), from, to, now);
    only_ok.add_play_raw(Some(utc(20250401, 12)), Some(20250401), from, to, now);
    only_ok.add_play_raw(Some(utc(20250615, 12)), None, from, to, now);
    assert!(matches_heard_filter(
        HeardFilter::OnlyThen,
        &only_ok,
        from,
        to,
        20261115,
        bounds,
    ));

    let mut only_straddle = only_ok;
    only_straddle.add_play_raw(Some(utc(20251230, 23)), None, from, to, now); // hi = 2026-01-01
    assert!(!matches_heard_filter(
        HeardFilter::OnlyThen,
        &only_straddle,
        from,
        to,
        20261115,
        bounds,
    ));

    // 3. `gone_quiet`: zoneless ending <= 2021-11-15 passes; straddling fails; open-hi fails.
    let mut quiet_ok = LifetimeStats::default();
    quiet_ok.add_play_raw(Some(utc(20211113, 12)), None, None, None, now); // hi = 2021-11-14
    assert!(matches_heard_filter(
        HeardFilter::GoneQuiet,
        &quiet_ok,
        None,
        None,
        20261115,
        bounds,
    ));

    let mut quiet_straddle = LifetimeStats::default();
    quiet_straddle.add_play_raw(Some(utc(20211115, 12)), None, None, None, now); // hi = 2021-11-16
    assert!(!matches_heard_filter(
        HeardFilter::GoneQuiet,
        &quiet_straddle,
        None,
        None,
        20261115,
        bounds,
    ));

    // Unresolved `event_at_ms IS NULL` play fails closed until bounds are resolved.
    let mut quiet_unresolved = quiet_ok;
    quiet_unresolved.add_play_raw(None, None, None, None, now);
    assert!(quiet_unresolved.needs_undated_bounds());
    assert!(!matches_heard_filter(
        HeardFilter::GoneQuiet,
        &quiet_unresolved,
        None,
        None,
        20261115,
        bounds,
    ));

    let mut quiet_open = quiet_unresolved;
    quiet_open.add_unknown_window(Some(utc(20200101, 0)), None, None, None);
    quiet_open.mark_undated_resolved();
    assert!(!matches_heard_filter(
        HeardFilter::GoneQuiet,
        &quiet_open,
        None,
        None,
        20261115,
        bounds,
    ));

    // 4. `came_back`:
    // (a) zoneless well before gap does not move B across 1-year line -> passes.
    let mut cb_ok = LifetimeStats::default();
    cb_ok.add_play_raw(Some(utc(20230601, 12)), Some(20230601), from, to, now);
    cb_ok.add_play_raw(Some(utc(20250601, 12)), Some(20250601), from, to, now);
    cb_ok.add_play_raw(Some(utc(20240501, 12)), None, from, to, now); // hi = 2024-05-02
    assert!(matches_heard_filter(
        HeardFilter::CameBack,
        &cb_ok,
        from,
        to,
        20261115,
        bounds,
    ));

    // (b) zoneless moving B across 1-year line -> fails.
    let mut cb_straddle = LifetimeStats::default();
    cb_straddle.add_play_raw(Some(utc(20230601, 12)), Some(20230601), from, to, now);
    cb_straddle.add_play_raw(Some(utc(20250601, 12)), Some(20250601), from, to, now);
    cb_straddle.add_play_raw(Some(utc(20240601, 12)), None, from, to, now); // hi = 2024-06-02
    assert!(!matches_heard_filter(
        HeardFilter::CameBack,
        &cb_straddle,
        from,
        to,
        20261115,
        bounds,
    ));

    // (c) single interval straddling fromDate where both branches >= 1 year -> passes.
    let two_yr_to = Some(20261231);
    let mut cb_one_straddle_ok = LifetimeStats::default();
    cb_one_straddle_ok.add_play_raw(
        Some(utc(20230101, 12)),
        Some(20230101),
        from,
        two_yr_to,
        now,
    );
    cb_one_straddle_ok.add_play_raw(
        Some(utc(20260601, 12)),
        Some(20260601),
        from,
        two_yr_to,
        now,
    );
    cb_one_straddle_ok.add_play_raw(Some(utc(20250101, 0)), None, from, two_yr_to, now);
    assert!(matches_heard_filter(
        HeardFilter::CameBack,
        &cb_one_straddle_ok,
        from,
        two_yr_to,
        20261115,
        bounds,
    ));
    // Two intervals straddling fromDate -> fails (one can land Dec 31, one Jan 1).
    let mut cb_two_straddle = cb_one_straddle_ok;
    cb_two_straddle.add_play_raw(Some(utc(20250101, 6)), None, from, two_yr_to, now);
    assert!(!matches_heard_filter(
        HeardFilter::CameBack,
        &cb_two_straddle,
        from,
        two_yr_to,
        20261115,
        bounds,
    ));

    // 5. Future-stamped play always excludes from all four filters.
    let mut with_future = only_ok;
    with_future.add_play_raw(Some(now + 60_000), Some(20261116), from, to, now);
    for f in [
        HeardFilter::New,
        HeardFilter::OnlyThen,
        HeardFilter::CameBack,
        HeardFilter::GoneQuiet,
    ] {
        assert!(!matches_heard_filter(
            f,
            &with_future,
            from,
            to,
            20261115,
            bounds
        ));
    }
}

#[test]
fn focused_lifetime_facts_own_plays_and_undated_intervals_end_to_end() {
    use ritornel_contract::{HeardFilter, HistoryScope, HistorySubject, HistoryWhen, Weekday};
    use ritornel_domain::history::start_of_day_ms;

    let rig = rig();
    let utc = |ymd: i64, hour: i64| start_of_day_ms(ymd, "UTC").unwrap() + hour * 3_600_000;
    let today = Today {
        now_ms: utc(20261115, 12),
        year: 2026,
        month: 11,
        date: 20261115,
    };
    let make = |at: i64, artist: &str, album: &str, title: &str, key: &str| {
        let mut r = scrobble(0, artist, album, title);
        r.played_at_ms = at;
        r.source_key = key.as_bytes().to_vec();
        r
    };
    // - "Zoneless Safe": 2 dated in 2025 + 1 zoneless mid-2025 -> New & OnlyThen
    // - "Zoneless Border": 2 dated in 2025 + 1 zoneless on 2025-01-01 -> neither New nor OnlyThen
    // - "Counter Quiet": 1 dated 2020 + 1 counter [2020-01-05, 2020-02-01] -> GoneQuiet
    // - "Counter Straddle": 1 dated 2020 + 1 counter [2020-01-05, 2022-01-01] -> NOT GoneQuiet
    // - "When Artist": 1 Mon + 2 Sat plays in 2025 -> OnlyThen even under weekend `when`
    rig.ingest(vec![
        make(
            utc(20250301, 10),
            "Zoneless Safe",
            "ZS LP",
            "ZS Song",
            "zs1",
        ),
        make(
            utc(20250401, 10),
            "Zoneless Safe",
            "ZS LP",
            "ZS Song",
            "zs2",
        ),
        make(
            utc(20250615, 12),
            "Zoneless Safe",
            "ZS LP",
            "ZS Song",
            "zs3",
        ),
        make(
            utc(20250301, 10),
            "Zoneless Border",
            "ZB LP",
            "ZB Song",
            "zb1",
        ),
        make(
            utc(20250401, 10),
            "Zoneless Border",
            "ZB LP",
            "ZB Song",
            "zb2",
        ),
        make(
            utc(20250101, 12),
            "Zoneless Border",
            "ZB LP",
            "ZB Song",
            "zb3",
        ),
        make(
            utc(20200601, 10),
            "Counter Quiet",
            "CQ LP",
            "CQ Song",
            "cq1",
        ),
        make(
            utc(20200602, 10),
            "Counter Quiet",
            "CQ LP",
            "CQ Song",
            "cq2",
        ),
        make(
            utc(20200601, 10),
            "Counter Straddle",
            "CS LP",
            "CS Song",
            "cs1",
        ),
        make(
            utc(20200602, 10),
            "Counter Straddle",
            "CS LP",
            "CS Song",
            "cs2",
        ),
        make(utc(20250303, 10), "When Artist", "WA LP", "WA Song", "wa1"), // Mon
        make(utc(20250308, 10), "When Artist", "WA LP", "WA Song", "wa2"), // Sat
        make(
            utc(20250315, 10),
            "When Artist",
            "WA LP 2",
            "WA Song",
            "wa3",
        ), // Sat
    ]);

    // Convert zs3 and zb3 into zoneless plays (local_date_ymd = NULL); convert
    // cq2 and cs2 into counter plays (event_at_ms = NULL, local_date_ymd = NULL,
    // with [not_before_ms, not_after_ms]).
    let zs3_ms = utc(20250615, 12);
    let zb3_ms = utc(20250101, 12);
    let cq2_ms = utc(20200602, 10);
    let nb_2020 = utc(20200105, 0);
    let na_2020 = utc(20200201, 0);
    let na_2022 = utc(20220101, 0);
    rig.library
        .write(
            WriteRequest {
                method: "test.make_zoneless_and_counter",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |w| {
                let c = w.connection();
                for ms in [zs3_ms, zb3_ms] {
                    c.execute(
                        "UPDATE play_event SET local_date_ymd = NULL, local_dow = NULL,
                         local_hour = NULL, zone_basis = 'none', calendar_basis = 'none'
                         WHERE event_at_ms = ?1",
                        [ms],
                    )?;
                    c.execute(
                        "UPDATE play_event_artist SET local_date_ymd = NULL
                         WHERE event_at_ms = ?1",
                        [ms],
                    )?;
                }
                for (name, na) in [("Counter Quiet", na_2020), ("Counter Straddle", na_2022)] {
                    let pe_id: i64 = c.query_row(
                        "SELECT pe.id FROM play_event pe
                         JOIN play_event_artist pa ON pa.play_event_id = pe.id
                         JOIN heard_artist ha ON ha.id = pa.heard_artist_id
                         WHERE ha.name = ?1 AND pe.event_at_ms = ?2",
                        (name, cq2_ms),
                        |r| r.get(0),
                    )?;
                    c.execute(
                        "UPDATE play_event SET event_at_ms = NULL, local_date_ymd = NULL,
                         local_dow = NULL, local_hour = NULL, time_anchor = 'none',
                         clock_basis = 'none', zone_basis = 'none', calendar_basis = 'none',
                         not_before_ms = ?2, not_after_ms = ?3
                         WHERE id = ?1",
                        (pe_id, nb_2020, na),
                    )?;
                    c.execute(
                        "UPDATE play_event_artist SET event_at_ms = NULL, local_date_ymd = NULL
                         WHERE play_event_id = ?1",
                        [pe_id],
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    let y2025 = HistoryScope {
        from_date: Some("2025-01-01".to_owned()),
        to_date: Some("2025-12-31".to_owned()),
        ..HistoryScope::default()
    };

    // Across artists, albums, AND songs: Zoneless Safe passes New & OnlyThen;
    // Zoneless Border fails both.
    for filter in [HeardFilter::New, HeardFilter::OnlyThen] {
        let params = HeardListParams {
            scope: Some(y2025.clone()),
            filter: Some(filter),
            ..HeardListParams::default()
        };
        let a = rig
            .history()
            .heard_artists(rig.listener, params.clone(), today)
            .unwrap();
        let al = rig
            .history()
            .heard_albums(rig.listener, params.clone(), today)
            .unwrap();
        let s = rig
            .history()
            .heard_songs(rig.listener, params, today)
            .unwrap();
        assert!(
            a.artists.iter().any(|x| x.name == "Zoneless Safe"),
            "{filter:?}"
        );
        assert!(
            !a.artists.iter().any(|x| x.name == "Zoneless Border"),
            "{filter:?}"
        );
        assert!(al.albums.iter().any(|x| x.name == "ZS LP"), "{filter:?}");
        assert!(!al.albums.iter().any(|x| x.name == "ZB LP"), "{filter:?}");
        assert!(s.songs.iter().any(|x| x.title == "ZS Song"), "{filter:?}");
        assert!(!s.songs.iter().any(|x| x.title == "ZB Song"), "{filter:?}");
    }

    // All-time GoneQuiet: Counter Quiet passes; Counter Straddle fails (artists, albums, songs).
    let q_params = HeardListParams {
        filter: Some(HeardFilter::GoneQuiet),
        ..HeardListParams::default()
    };
    let qa = rig
        .history()
        .heard_artists(rig.listener, q_params.clone(), today)
        .unwrap();
    let qal = rig
        .history()
        .heard_albums(rig.listener, q_params.clone(), today)
        .unwrap();
    let qs = rig
        .history()
        .heard_songs(rig.listener, q_params, today)
        .unwrap();
    assert_eq!(
        qa.artists
            .iter()
            .map(|x| x.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Counter Quiet"]
    );
    assert_eq!(
        qal.albums
            .iter()
            .map(|x| x.name.as_str())
            .collect::<Vec<_>>(),
        vec!["CQ LP"]
    );
    assert_eq!(
        qs.songs
            .iter()
            .map(|x| x.title.as_str())
            .collect::<Vec<_>>(),
        vec!["CQ Song"]
    );

    // `when` narrows `plays` (2 Saturday plays) while `lifetimePlays` stays 3
    // and `only_then` evaluates entity-wide plays (passes with 3 >= 3).
    let we = HistoryScope {
        when: Some(HistoryWhen {
            weekdays: Some(vec![Weekday::Saturday]),
            ..HistoryWhen::default()
        }),
        ..y2025.clone()
    };
    let we_only = rig
        .history()
        .heard_artists(
            rig.listener,
            HeardListParams {
                scope: Some(we),
                filter: Some(HeardFilter::OnlyThen),
                ..HeardListParams::default()
            },
            today,
        )
        .unwrap();
    let wa = we_only
        .artists
        .iter()
        .find(|a| a.name == "When Artist")
        .expect("When Artist should pass only_then under Saturday filter");
    assert_eq!(wa.heard.plays, 2);
    assert_eq!(wa.heard.lifetime_plays, Some(3));
    // Zoneless Safe also played on Saturday 2025-03-01 with 3 in-year plays (1 zoneless).
    assert!(we_only.artists.iter().any(|a| a.name == "Zoneless Safe"));

    // `scope.subject` narrows `plays` (2 plays on WA LP) while `lifetimePlays` stays 3
    // and `only_then` still evaluates entity-wide plays (passes with 3 >= 3).
    let subj_only = rig
        .history()
        .heard_artists(
            rig.listener,
            HeardListParams {
                scope: Some(HistoryScope {
                    subject: Some(HistorySubject::album_keys(
                        "when artist".to_owned(),
                        "wa lp".to_owned(),
                    )),
                    ..y2025
                }),
                filter: Some(HeardFilter::OnlyThen),
                ..HeardListParams::default()
            },
            today,
        )
        .unwrap();
    assert_eq!(subj_only.artists.len(), 1);
    assert_eq!(subj_only.artists[0].name, "When Artist");
    assert_eq!(subj_only.artists[0].heard.plays, 2);
    assert_eq!(subj_only.artists[0].heard.lifetime_plays, Some(3));
}

#[test]
fn focused_neighbors_self_transition_and_session_boundary() {
    use ritornel_contract::{
        HistoryNeighborsParams, HistoryScope, HistorySubject, NeighborDirection,
    };
    use ritornel_domain::history::start_of_day_ms;

    let rig = rig();
    let base = start_of_day_ms(20250601, "UTC").unwrap() + 12 * 3_600_000;
    let make = |offset_min: i64, title: &str, key: &str| {
        let mut r = scrobble(0, "Near Band", "Near LP", title);
        r.played_at_ms = base + offset_min * 60_000;
        r.source_key = key.as_bytes().to_vec();
        r
    };
    // Session 1: Target -> Target (self, excluded) -> NextSame (4m later, counted)
    // Gap 40m -> Session 2: Target (48m) -> Gap 40m -> Session 3: AfterBreak (88m)
    rig.ingest(vec![
        make(0, "Target", "n1"),
        make(4, "Target", "n2"),
        make(8, "NextSame", "n3"),
        make(48, "Target", "n4"),
        make(88, "AfterBreak", "n5"),
    ]);

    let next = rig
        .history()
        .history_neighbors(
            rig.listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "near band".to_owned(),
                        "target".to_owned(),
                    )),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            rig.today(),
        )
        .unwrap();
    // Only Target(n2) -> NextSame(n3) counts; n1->n2 is self; n3->n4 is past session gap.
    assert_eq!(next.total, 1);
    assert_eq!(next.songs[0].title, "NextSame");
    assert_eq!(next.songs[0].heard.plays, 1);
    assert_eq!(next.songs[0].heard.last_played_before_scope, None);

    // Target(n1) has no previous; Target(n2)'s previous is Target(n1) (self-transition -> 0).
    let prev = rig
        .history()
        .history_neighbors(
            rig.listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "near band".to_owned(),
                        "target".to_owned(),
                    )),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Previous,
                order: None,
                limit: None,
                offset: None,
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(prev.total, 0);
}

#[test]
fn focused_neighbors_bound_self_transition_merged_recording_and_exact_30min_gap() {
    use ritornel_contract::{
        HistoryNeighborsParams, HistoryPlaysParams, HistoryScope, HistorySubject,
        NeighborDirection, RecordingId,
    };
    use ritornel_domain::history::{SESSION_GAP_MS, start_of_day_ms};

    let rig = rig();
    rig.record(
        &["Bound Band"],
        "Bound LP",
        &[
            "Canon Cut",
            "Old Cut",
            "Same Session",
            "Under 30m",
            "Exact 30m",
        ],
    );
    let canon_subject = rig
        .library
        .read(|c| {
            let pid: [u8; 16] = c.query_row(
                "SELECT public_uuid FROM recording WHERE display_title = 'Canon Cut'",
                [],
                |r| r.get(0),
            )?;
            Ok(HistorySubject::song_recording(RecordingId::from_bytes(pid)))
        })
        .unwrap();

    // Merge Old Cut -> Canon Cut via entity_successor so predecessor plays
    // canonicalize to Canon Cut and self-transitions across the merge are suppressed.
    let base = start_of_day_ms(20250602, "UTC").unwrap() + 10 * 3_600_000;
    let dur: i64 = 200_000; // Rig::record sets display_duration_ms = 200_000
    let make = |at_ms: i64, artist: &str, album: &str, title: &str, key: &str| {
        let mut r = scrobble(0, artist, album, title);
        r.played_at_ms = at_ms;
        r.source_key = key.as_bytes().to_vec();
        r
    };
    // Bound sequence (duration = 200_000 ms each):
    // 1. Canon Cut @ t0
    // 2. Canon Cut @ t0 + 250_000 (direct bound self-transition -> excluded)
    // 3. Old Cut   @ t0 + 500_000 (merged predecessor self-transition -> excluded)
    // 4. Same Session @ t0 + 750_000 (valid same-session next of Old Cut)
    // 5. Canon Cut @ t1 = t0 + 5_000_000 (new session)
    // 6. Under 30m @ t1 + dur + (SESSION_GAP_MS - 1) (gap = 1_799_999 ms -> SAME session)
    // 7. Canon Cut @ t2 = t1 + 10_000_000 (new session)
    // 8. Exact 30m @ t2 + dur + SESSION_GAP_MS (gap = 1_800_000 ms -> NEW session, kills >= -> >)
    //
    // Unbound sequence (no duration -> gap is start-to-start):
    // 9.  Unbound A @ t3
    // 10. Unbound In @ t3 + (SESSION_GAP_MS - 1) (gap = 1_799_999 ms -> SAME session)
    // 11. Unbound A @ t4 = t3 + 10_000_000
    // 12. Unbound Out @ t4 + SESSION_GAP_MS (gap = 1_800_000 ms -> NEW session)
    let t0 = base;
    let t1 = t0 + 5_000_000;
    let t2 = t1 + 10_000_000;
    let t3 = t2 + 10_000_000;
    let t4 = t3 + 10_000_000;
    rig.ingest(vec![
        make(t0, "Bound Band", "Bound LP", "Canon Cut", "b1"),
        make(t0 + 250_000, "Bound Band", "Bound LP", "Canon Cut", "b2"),
        make(t0 + 500_000, "Bound Band", "Bound LP", "Old Cut", "b3"),
        make(t0 + 750_000, "Bound Band", "Bound LP", "Same Session", "b4"),
        make(t1, "Bound Band", "Bound LP", "Canon Cut", "b5"),
        make(
            t1 + dur + SESSION_GAP_MS - 1,
            "Bound Band",
            "Bound LP",
            "Under 30m",
            "b6",
        ),
        make(t2, "Bound Band", "Bound LP", "Canon Cut", "b7"),
        make(
            t2 + dur + SESSION_GAP_MS,
            "Bound Band",
            "Bound LP",
            "Exact 30m",
            "b8",
        ),
        make(t3, "Gap Band", "Gap LP", "Unbound A", "u1"),
        make(
            t3 + SESSION_GAP_MS - 1,
            "Gap Band",
            "Gap LP",
            "Unbound In",
            "u2",
        ),
        make(t4, "Gap Band", "Gap LP", "Unbound A", "u3"),
        make(
            t4 + SESSION_GAP_MS,
            "Gap Band",
            "Gap LP",
            "Unbound Out",
            "u4",
        ),
    ]);

    rig.library
        .write(
            request("test.merge_old_cut")
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            |write| {
                let c = write.connection();
                let old_id: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Old Cut'",
                    [],
                    |r| r.get(0),
                )?;
                let canon_id: i64 = c.query_row(
                    "SELECT id FROM recording WHERE display_title = 'Canon Cut'",
                    [],
                    |r| r.get(0),
                )?;
                c.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev) \
                     VALUES (?1, 'recording', ?2, ?3)",
                    (old_id, canon_id, write.rev()),
                )?;
                crate::history_store::catalog_changed(write, None)?;
                Ok(String::new())
            },
        )
        .unwrap();

    let next_bound = rig
        .history()
        .history_neighbors(
            rig.listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(canon_subject.clone()),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            rig.today(),
        )
        .unwrap();
    let mut next_titles: Vec<&str> = next_bound.songs.iter().map(|s| s.title.as_str()).collect();
    next_titles.sort_unstable();
    assert_eq!(
        next_titles,
        vec!["Same Session", "Under 30m"],
        "direct & merged bound self-transitions and exact 30m gap must be excluded"
    );

    let prev_bound = rig
        .history()
        .history_neighbors(
            rig.listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(canon_subject),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Previous,
                order: None,
                limit: None,
                offset: None,
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(
        prev_bound.total, 0,
        "previous of Canon Cut / Old Cut are only self-transitions or past session breaks"
    );

    let next_unbound = rig
        .history()
        .history_neighbors(
            rig.listener,
            HistoryNeighborsParams {
                scope: HistoryScope {
                    subject: Some(HistorySubject::song_keys(
                        "gap band".to_owned(),
                        "unbound a".to_owned(),
                    )),
                    ..HistoryScope::default()
                },
                direction: NeighborDirection::Next,
                order: None,
                limit: None,
                offset: None,
            },
            rig.today(),
        )
        .unwrap();
    assert_eq!(next_unbound.total, 1);
    assert_eq!(next_unbound.songs[0].title, "Unbound In");

    // Confirm `history.plays` session_start agrees at the exact 1_799_999 vs 1_800_000 ms boundary.
    let plays = rig
        .history()
        .history_plays(
            rig.listener,
            HistoryPlaysParams {
                limit: Some(20),
                ..HistoryPlaysParams::default()
            },
            rig.today(),
        )
        .unwrap();
    let start_flag = |title: &str| {
        plays
            .plays
            .iter()
            .find(|p| p.play.title.as_deref() == Some(title))
            .unwrap_or_else(|| panic!("missing play {title}"))
            .session_start
    };
    assert!(!start_flag("Under 30m"));
    assert!(start_flag("Exact 30m"));
    assert!(!start_flag("Unbound In"));
    assert!(start_flag("Unbound Out"));
}

#[test]
fn span_cohorts_follow_merges_guest_first_year_and_unlinked_plays_matching_stream() {
    use ritornel_contract::{HistoryScope, HistorySpanParams, SpanGranularity, SpanLayers};

    let rig = rig();
    rig.record(&["Old Alias"], "Early LP", &["Origin"]);
    rig.record(&["Canon Band"], "Later LP", &["Return"]);
    rig.record(&["Guest Star"], "Solo LP", &["Solo"]);

    // Distinct years: 1500 days back (2022), 1050 days back (2023), 300 days back (2026).
    rig.ingest(vec![
        scrobble(1500, "Old Alias", "Early LP", "Origin"),
        scrobble(1050, "Canon Band", "Later LP", "Return"),
        scrobble(300, "Canon Band", "Later LP", "Return"),
        scrobble(300, "Guest Star", "Solo LP", "Solo"),
        scrobble(300, "Stream Only", "Web LP", "Cloud"),
    ]);

    let t_duet = T0 - 1050 * DAY;
    let t_blank = T0 - 300 * DAY;
    let ymd_utc = |ms: i64| {
        ritornel_domain::history::local_time(ms, "UTC")
            .unwrap()
            .date
    };
    let duet_ymd = ymd_utc(t_duet);
    let blank_ymd = ymd_utc(t_blank);
    let blank_year = i32::try_from(blank_ymd / 10_000).unwrap();
    let old_year = i32::try_from(ymd_utc(T0 - 1500 * DAY) / 10_000).unwrap();
    let duet_year = i32::try_from(duet_ymd / 10_000).unwrap();
    assert!(old_year < duet_year && duet_year < blank_year);

    rig.library
        .write(
            request("test.merge_and_duet")
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                let conn = write.connection();
                let old_id: i64 = conn.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Old Alias'",
                    [],
                    |r| r.get(0),
                )?;
                let canon_id: i64 = conn.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Canon Band'",
                    [],
                    |r| r.get(0),
                )?;
                let rev = write.rev();
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev) \
                     VALUES (?1, 'artist', ?2, ?3)",
                    (old_id, canon_id, rev),
                )?;
                crate::history_store::catalog_changed(write, None)?;

                // Attach Guest Star as second artist on the 2023 Canon Band play
                // (so Guest Star's earliest play is as a guest on that duet).
                let listener_key: i64 =
                    conn.query_row("SELECT id FROM listener LIMIT 1", [], |r| r.get(0))?;
                let guest_ha: i64 = conn.query_row(
                    "SELECT ha.id FROM heard_artist ha \
                     JOIN artist a ON a.id = coalesce(ha.artist_id, ha.library_artist_id) \
                     WHERE a.display_name = 'Guest Star' LIMIT 1",
                    [],
                    |r| r.get(0),
                )?;
                let duet_pe: i64 = conn.query_row(
                    "SELECT id FROM play_event WHERE listener_id = ?1 AND event_at_ms = ?2 LIMIT 1",
                    (listener_key, t_duet),
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT OR IGNORE INTO play_event_artist \
                     (play_event_id, heard_artist_id, listener_id, counted, local_date_ymd, \
                      event_at_ms, rev) \
                     VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
                    (duet_pe, guest_ha, listener_key, duet_ymd, t_duet, rev),
                )?;

                // Add one unlinked (blank-artist) dated play in `blank_year` so the
                // dated fallback path runs and is checked against history.stream.
                conn.execute(
                    "INSERT INTO play_event \
                     (public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour, \
                      local_dow, clock_basis, time_anchor, zone_basis, calendar_basis, \
                      evidence_class, outcome, counts, count_basis, play_rule_version, \
                      grouper_version, excluded, is_ours, rev) \
                     VALUES (?1, ?2, ?3, ?4, 14, 2, 'source_utc', 'start', 'assumed', \
                             'zone', 'observed', 'listened', 1, 'source_verdict', \
                             2, 7, 0, 1, ?5)",
                    ([0xAAu8; 16], listener_key, t_blank, blank_ymd, rev),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let stream = rig
        .history()
        .history_stream(rig.listener, rig.today())
        .unwrap();
    let span_all = rig
        .history()
        .history_span(
            rig.listener,
            HistorySpanParams {
                scope: None,
                by: SpanGranularity::Month,
                top_kind: None,
                top_limit: None,
                layers: Some(SpanLayers::FirstPlayedYear),
            },
            rig.today(),
        )
        .unwrap();
    let span_dated = rig
        .history()
        .history_span(
            rig.listener,
            HistorySpanParams {
                scope: Some(HistoryScope {
                    from_date: Some(format!("{blank_year:04}-01-01")),
                    to_date: Some(format!("{blank_year:04}-12-31")),
                    ..HistoryScope::default()
                }),
                by: SpanGranularity::Day,
                top_kind: None,
                top_limit: None,
                layers: Some(SpanLayers::FirstPlayedYear),
            },
            rig.today(),
        )
        .unwrap();

    let from_ym = stream.from_month.as_deref().unwrap();
    let fy: i32 = from_ym[..4].parse().unwrap();
    let fm: i32 = from_ym[5..7].parse().unwrap();
    let mut stream_target: std::collections::BTreeMap<i32, u64> = Default::default();
    for layer in &stream.layers {
        for (i, &n) in layer.plays.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let m0 = fy * 12 + (fm - 1) + i as i32;
            if m0.div_euclid(12) == blank_year {
                *stream_target.entry(layer.year).or_default() += n;
            }
        }
    }
    let year_prefix = format!("{blank_year:04}-");
    let span_from_all: std::collections::BTreeMap<i32, u64> = span_all
        .buckets
        .iter()
        .filter(|b| b.period.starts_with(&year_prefix))
        .flat_map(|b| b.layers.iter())
        .fold(Default::default(), |mut acc, l| {
            let y: i32 = span_all.series[l.series as usize].name.parse().unwrap();
            *acc.entry(y).or_default() += l.plays;
            acc
        });
    for s in &span_all.series {
        assert_eq!(
            s.cohort_year,
            Some(s.name.parse::<i32>().unwrap()),
            "cohort series must carry numeric cohortYear matching name"
        );
    }
    let span_from_dated: std::collections::BTreeMap<i32, u64> = span_dated
        .series
        .iter()
        .map(|s| {
            let y = s
                .cohort_year
                .expect("cohortYear must be present on cohort series");
            assert_eq!(s.name, format!("{y:04}"));
            (y, s.plays)
        })
        .collect();

    assert_eq!(span_from_all, stream_target);
    assert_eq!(span_from_dated, stream_target);
    assert_eq!(
        span_from_dated.get(&old_year).copied(),
        Some(1),
        "merged Canon Band inherits Old Alias's earliest cohort year"
    );
    assert_eq!(
        span_from_dated.get(&duet_year).copied(),
        Some(1),
        "Guest Star inherits cohort year from earlier guest duet"
    );
    assert_eq!(
        span_from_dated.get(&blank_year).copied(),
        Some(2),
        "Stream Only + unlinked blank play land in their own first year"
    );
}
