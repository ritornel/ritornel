//! A restored copy of an on-demand backup, compared table by table with the
//! idle hub it was taken from, as "Verifying backups and restores" in
//! docs/internals/cutover.md describes.
//!
//! The hub is built through its calls: two Last.fm accounts signed in
//! against the fake service, scrobbling on, and plays sent and accepted.
//! What only an import or an earlier restore leaves behind (a dormant hold,
//! a post-restore window, a delivery an import marked to be sent again) is
//! written into the stopped hub's library before the backup is taken. So are a
//! decision about which album its release is, what a service said about who made
//! one, and a cover that was downloaded.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    AlbumsList, LibraryCreate, LibraryScan, PlaybackPlay, ServerBackup, ServerStatus, SourcesAdd,
    TracksList,
};
use ritornel_client::contract::{
    BackupParams, CONTRACT_VERSION, ClientKind, CommandId, Event, HelloParams,
    IdentificationListParams, LibraryCreateParams, ListParams, NoParams, PlaySource,
    PlaybackPlayParams, ScanStartParams, SourcesAddParams, TokenRole, Topic,
};
use ritornel_engine::credit_sources::{Choice, Document, Said, Subject, store as keep};
use ritornel_engine::identification::{
    Candidate, Decision, Fit, Identified, Identifier, Match, Policy, Summary, Versions,
};
use ritornel_engine::{Clock, LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest};
use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
use ritornel_server::{
    Bounds, HeldDir, LastfmRun, Listen, Output, PlaybackRun, Run, Server, WatchRun,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;

use super::support::{Scratch, bounded, key};
use super::tone;

/// The detail an import leaves on a delivery the service does not have.
const SEND_AGAIN: &str = "an import found that the service does not have it";

/// A PNG of one pixel.
const PICTURE: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 144, 11, 232, 1, 0, 1, 138,
    0, 251, 147, 186, 122, 255, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

// The source runs two hours before the restore, including its last folder scan.
#[derive(Debug)]
struct SourceClock;

impl Clock for SourceClock {
    fn now_ms(&self) -> i64 {
        SystemClock.now_ms() - 2 * 60 * 60 * 1000
    }
}

/// Stores what a listener chose and refused for the only release of the stopped
/// server on `data_dir`, and a decision about it as a background lookup would
/// have.
fn decide(data_dir: &Path, shows: Cover) {
    let (clock, entropy) = (Arc::new(SourceClock), Arc::new(OsEntropy));
    let server = data_dir.join("server.db");
    let server = ServerStore::open(&server, clock.clone(), entropy.clone()).unwrap();
    let hub = server.identity().unwrap().unwrap().server_id;
    let library = data_dir.join("library.db");
    let library = LibraryStore::open(&library, hub, clock, entropy).unwrap();
    let id = |value: &str| Identifier {
        scheme: "discogs:master".to_owned(),
        value: value.to_owned(),
    };
    let album = |value: &str| Summary {
        edition: None,
        album: Some(id(value)),
        title: "Invented Album".to_owned(),
        artist: "Invented Artist".to_owned(),
        year: Some(1987),
        country: Some("JP".to_owned()),
        formats: vec!["CD".to_owned()],
        link: None,
        track_count: 2,
    };
    let candidate = |of: Summary| Candidate {
        edition: of.edition,
        album: of.album,
        title: of.title,
        artist: of.artist,
        year: of.year,
        country: of.country,
        formats: of.formats,
        link: of.link,
        album_title: None,
        version_notes: Vec::new(),
        disambiguation: None,
        edition_track_count: None,
        composers: Vec::new(),
        non_audio: Vec::new(),
        barcode: None,
        relaxed: false,
        media: Vec::new(),
        artists: Vec::new(),
        tracks: Vec::new(),
    };
    let tie = || Decision::Tie(vec![candidate(album("1")), candidate(album("2"))]);
    let suggestion = || {
        Decision::Ask(Match {
            found: candidate(album("2")),
            fit: Fit::Exact,
            complete: true,
            reason: None,
        })
    };
    let store = |decision: Decision| {
        let read = library.identifiable().unwrap().unwrap();
        assert_eq!(read.releases.len(), 1);
        let (release, evidence) = &read.releases[0];
        let found = Identified {
            step: Some("disc_id"),
            decision,
        };
        // By the policy in force, or the next start withdraws it.
        let versions = Versions {
            policy: Policy::shipped().unwrap().recorded_version(),
            reader: "invented".to_owned(),
        };
        let all = BTreeMap::from([(*release, found.into_stored(evidence, versions).unwrap())]);
        assert!(library.store_decisions(read.mark, all.into()).unwrap());
        *release
    };
    let release = store(tie());
    let request = || WriteRequest {
        method: "test.decide",
        command: None,
        client: None,
    };
    let seen = || {
        let params = IdentificationListParams {
            release_id: Some(release.into()),
            ..Default::default()
        };
        let mut list = library.identifications(&params, false).unwrap();
        (release, list.identifications.remove(0).seen)
    };
    let done = |_, _| String::new();
    library
        .accept_match(request(), seen(), id("1"), done)
        .unwrap();
    // It takes the choice back, so that the release is looked up again.
    library
        .refuse_match(request(), seen(), id("1"), done)
        .unwrap();
    store(match shows {
        Cover::Suggested => suggestion(),
        Cover::WithArtist => matched_release(&library),
        _ => tie(),
    });

    let of = Subject {
        source: "invented".to_owned(),
        id: Identifier {
            scheme: "invented:release".to_owned(),
            value: "1".to_owned(),
        },
    };
    let to = of.id.clone();
    let document = Document {
        of,
        snapshot: Some("invented".to_owned()),
        version: 1_001,
        said: Said::Found(r#"{"format":1,"kind":"release","body":{}}"#.to_owned()),
    };
    keep(&library, vec![document]).unwrap();
    let choice = Choice {
        documents: vec![to.clone()],
        linked: None,
        basis: "invented".to_owned(),
    };
    let stored = library.store_credit_choice(&to, "invented", choice, None);
    assert!(stored.unwrap());
}

const ARTIST_ID: &str = "00000000-0000-4000-8000-000000000073";

/// The only source of the artist's ID on both sides of the restore.
fn matched_release(library: &LibraryStore) -> Decision {
    use ritornel_engine::credit_sources::documents;
    use ritornel_engine::identification::{Match, candidate};
    use ritornel_source::{Contributor, CreditDescription, Evidence, ExternalId, ReleaseCredits};

    let release = ReleaseCredits {
        edition: ExternalId::new(
            "musicbrainz:release",
            "00000000-0000-4000-8000-000000000071",
        ),
        title: "Invented Album".to_owned(),
        artists: vec![Contributor {
            name: "Invented Artist".to_owned(),
            own_name: None,
            ids: vec![ExternalId::new("musicbrainz:artist", ARTIST_ID)],
            placeholder: false,
        }],
        album: None,
        album_title: None,
        version_notes: vec![],
        disambiguation: None,
        album_artists: vec![],
        tracks: vec![],
        disc_tracks: vec![],
        credits: vec![],
        links: vec![],
        pressing: Default::default(),
        details: Default::default(),
    };
    let description = CreditDescription {
        evidence: Evidence::Recordings,
        supplies: &[],
        reader_version: 1,
    };
    let found = candidate(&release, None);
    let docs = documents(
        "musicbrainz",
        &description,
        found.id().unwrap(),
        Some(&release),
    );
    keep(library, docs).unwrap();
    Decision::Attach(Match {
        found,
        fit: Fit::Exact,
        complete: true,
        reason: None,
    })
}

/// What the only release of the hub shows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cover {
    /// The one that was downloaded, as its files have none.
    Automatic,
    /// The same, as the listener picked it.
    Picked,
    /// One that the listener picked before it was downloaded, and that turned out to be
    /// the picture in its folder.
    PickedFromFolder,
    /// The small one in its folder, as the listener chose it over the one that was
    /// downloaded.
    OwnFromFolder,
    /// The automatic one, beside a portrait of the artist that was downloaded, a header
    /// that the listener picked, and the portraits of two people that an album credits.
    WithArtist,
    /// One that was found by a suggested match, which the restored hub does not go by.
    Suggested,
}

/// Has this cover show for the only release of the stopped hub in `data_dir`.
fn cover(data_dir: &Path, cover: Cover) {
    use ritornel_engine::artwork::{
        ArtworkAnswer, ArtworkOf, ArtworkOffer, AskedBy, KeyKind, NewChoice, OfferId, PersonId,
        PickedPicture,
    };
    use ritornel_engine::covers::{Covers, FetchedPicture};

    let (clock, entropy) = (Arc::new(SourceClock), Arc::new(OsEntropy));
    let path = data_dir.join("server.db");
    let server = ServerStore::open(&path, clock.clone(), entropy.clone()).unwrap();
    let hub = server.identity().unwrap().unwrap().server_id;
    let library = LibraryStore::open(&data_dir.join("library.db"), hub, clock, entropy).unwrap();
    let library = library.with_suggested_covers(cover == Cover::Suggested);
    let release = ArtworkOf::Cover(library.identifiable().unwrap().unwrap().releases[0].0);
    let covers = Covers::new(&data_dir.join("cache")).unwrap();
    // Has a picture offered, and gives what names it.
    let offered = |of: ArtworkOf, kind: KeyKind| {
        let by = AskedBy {
            source: "invented".to_owned(),
            kind,
            value: "key".to_owned(),
        };
        let offer = ArtworkOffer {
            reference: "front".to_owned(),
            address: Some("https://pictures.invalid/front".to_owned()),
            size: None,
            credit: None,
        };
        let answer = ArtworkAnswer {
            of: library.artwork_record(of).unwrap().unwrap().of,
            by: by.clone(),
            cassette_only: false,
            offers: vec![offer],
        };
        assert!(library.store_artwork_answer(answer).unwrap());
        let reference = "front".to_owned();
        OfferId { of, by, reference }
    };
    let store = |of: &OfferId, picture: &FetchedPicture| {
        let state = library.artwork_record(of.of).unwrap().unwrap().of;
        let stored = covers.store_fetched_picture(&library, &server, &state, of.clone(), picture);
        assert!(stored.unwrap().is_some());
    };
    let choose = |of: ArtworkOf, choice: NewChoice| {
        let subject = of.target().unwrap().into();
        let seen = library.artwork_choices(subject).unwrap().unwrap().seen;
        let request = WriteRequest {
            method: "test.pick",
            command: None,
            client: None,
        };
        let chosen =
            library.choose_artwork(request, (of, seen), choice, None, |_, _| String::new());
        chosen.unwrap();
    };
    let pick = |of: ArtworkOf, picture: Option<&FetchedPicture>| {
        let picked = PickedPicture {
            source: "invented".to_owned(),
            asset: "front".to_owned(),
            address: Some("https://pictures.invalid/front".to_owned()),
            credit: None,
            link: None,
            hash: picture.map(|of| ritornel_contract::hex::encode(&of.content_hash())),
            width: None,
            height: None,
            found_by: None,
            edition_unsure: true,
        };
        choose(of, NewChoice::Picture(picked));
    };
    let large = image::DynamicImage::new_rgb8(500, 500);
    let picture = if cover == Cover::OwnFromFolder {
        FetchedPicture::cut_out(PICTURE, &large, (500, 500), "front").unwrap()
    } else {
        FetchedPicture::decode(PICTURE.to_vec()).unwrap()
    };
    let by_match = cover == Cover::Suggested;
    let front = offered(
        release,
        if by_match {
            KeyKind::ReleaseGroup
        } else {
            KeyKind::Names
        },
    );
    if cover == Cover::PickedFromFolder {
        pick(release, None);
    }
    store(&front, &picture);
    if cover != Cover::PickedFromFolder {
        let shown = covers.show_fetched_picture(&library, &server, front);
        assert!(shown.unwrap());
    }
    if cover == Cover::Picked {
        pick(release, Some(&picture));
    }
    if cover == Cover::OwnFromFolder {
        choose(release, NewChoice::Own);
    }
    if cover == Cover::WithArtist {
        let artists = library.list_artists(&ListParams::default()).unwrap();
        let id = artists.items[0].artist_id.into();
        // Each is a picture of its own, as crops are.
        let cut = |made_by: &str| {
            let whole = ritornel_engine::covers::decode(PICTURE).unwrap();
            FetchedPicture::cut_out(PICTURE, &whole, (9, 9), made_by).unwrap()
        };
        // Neither of the people is an artist of the library.
        let people = [PersonId::MusicBrainz(id), PersonId::Discogs(72)];
        let portraits = [
            (ArtworkOf::Portrait(id), KeyKind::Artist),
            (ArtworkOf::Person(people[0]), KeyKind::Artist),
            (ArtworkOf::Person(people[1]), KeyKind::LinkedArtist),
        ];
        for (of, kind) in portraits {
            let portrait = offered(of, kind);
            store(&portrait, &cut(&format!("portrait of {}", of.key())));
            let shown = covers.show_fetched_picture(&library, &server, portrait);
            assert!(shown.unwrap());
        }
        let people = BTreeSet::from(people);
        let shown = library.credits_snapshot(|at| at.portraits(&people, |_| true));
        assert_eq!(shown.unwrap().len(), 2);
        let (header, picture) = (ArtworkOf::Header(id), cut("header"));
        let state = library.artwork_record(header).unwrap().unwrap().of;
        assert_eq!(state.matched().unwrap().value, ARTIST_ID);
        store(&offered(header, KeyKind::Artist), &picture);
        pick(header, Some(&picture));
    }
}

async fn start(data_dir: &Path, run: Run) -> (Server, Client) {
    let server = Server::start_run(
        HeldDir::take(data_dir.to_path_buf()).unwrap(),
        Listen::on_port(0),
        Arc::new(SourceClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        Run {
            name: Some("Rehearsal Hub".to_owned()),
            watch: WatchRun::on(),
            ..run
        },
    )
    .await
    .unwrap();
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    hello(&client).await;
    (server, client)
}

async fn hello(client: &Client) {
    client
        .hello(&HelloParams {
            presence: None,
            name: "restore-diff-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
}

/// A run that plays at a hundred times real time and talks to `fake`.
fn with_lastfm(fake: &FakeLastfm, backup_dir: &Path) -> Run {
    Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 100 }),
            ..PlaybackRun::default()
        },
        lastfm: LastfmRun {
            credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
            base_url: Some(fake.base_url()),
            ..LastfmRun::default()
        },
        backup_dir: Some(backup_dir.to_path_buf()),
        ..Run::default()
    }
}

async fn sign_in(client: &Client, fake: &FakeLastfm) {
    fake.approve_after(0);
    let login = client
        .call_raw("lastfm.signInStart", json!({}))
        .await
        .unwrap();
    let finish = json!({
        "serviceAuthId": login["serviceAuthId"],
        "commandId": CommandId::from(key()),
    });
    client
        .call_raw("lastfm.signInFinish", finish)
        .await
        .unwrap();
}

async fn scan(client: &mut Client, folder: &Path) {
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    client.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    client.unsubscribe(&[Topic::Jobs]).await.unwrap();
}

fn read_only(path: &Path) -> Connection {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// Waits until `sql`, read from the running server's `db`, counts `want`.
async fn until_counts(db: &Path, sql: &str, want: i64) {
    while count(&read_only(db), sql) != want {
        // sleep: the scrobbler's answer lands in the library with no event a
        // test can follow; `bounded` limits the wait.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the next start of the stopped server on `data_dir` would look for joins.
fn would_look(data_dir: &Path) -> bool {
    let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
    let server = data_dir.join("server.db");
    let server = ServerStore::open(&server, clock.clone(), entropy.clone()).unwrap();
    let hub = server.identity().unwrap().unwrap().server_id;
    let library = data_dir.join("library.db");
    let library = LibraryStore::open(&library, hub, clock, entropy).unwrap();
    let note = library.unreconciled(&Policy::shipped().unwrap());
    note.unwrap().is_some()
}

/// A backup taken on demand, retried while the library is still settling.
async fn backup(client: &Client) -> PathBuf {
    loop {
        match client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
        {
            Ok(done) => return PathBuf::from(done.backup.path.unwrap()),
            Err(ritornel_client::Error::Call(rpc))
                if rpc.data.details.get("reason").and_then(|r| r.as_str())
                    == Some("library_settling") =>
            {
                // sleep: between retries while catalog projection settles;
                // `bounded` limits the wait.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(other) => panic!("the backup failed: {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_restore_matches_documented_allowances() {
    restore_matches(Cover::Automatic).await;
}

/// The choice stands, and its row has no picture until it is downloaded again.
#[tokio::test]
async fn restored_pick_matches_documented_allowances() {
    restore_matches(Cover::Picked).await;
}

/// Its row keeps the picture, though the choice does not say which bytes that is.
#[tokio::test]
async fn restored_pick_shows_from_a_file() {
    restore_matches(Cover::PickedFromFolder).await;
}

/// Its row is as it was, as no picture of the cache is in it.
#[tokio::test]
async fn restored_choice_of_the_files_own_cover_shows() {
    restore_matches(Cover::OwnFromFolder).await;
}

#[tokio::test]
async fn restored_hub_with_pictures_of_an_artist_matches() {
    restore_matches(Cover::WithArtist).await;
}

/// The setting is off there, and the cover goes in the one write that lets go of its bytes.
#[tokio::test]
async fn restored_hub_without_suggested_covers_matches() {
    restore_matches(Cover::Suggested).await;
}

async fn restore_matches(shows: Cover) {
    bounded(async {
        let scratch = Scratch::new("ritornel-restore-diff-");
        let source_dir = scratch.0.join("source");
        let backups = scratch.0.join("backups");
        std::fs::create_dir(&backups).unwrap();
        let folder = scratch.0.join("music");
        std::fs::create_dir(&folder).unwrap();
        // Long enough for a play to count and be sent.
        tone::write_aiff(&folder.join("01.aiff"), "Paper Kites", "1", 440.0, 40);
        tone::write_aiff(&folder.join("02.aiff"), "River Stones", "2", 660.0, 40);
        let is_in_folder = matches!(shows, Cover::PickedFromFolder | Cover::OwnFromFolder);
        if is_in_folder {
            std::fs::write(folder.join("cover.png"), PICTURE).unwrap();
        }

        // An account signed in once and signed out: the hub keeps it.
        let former = FakeLastfm::start("former", vec![]);
        let (server, mut client) = start(&source_dir, with_lastfm(&former, &backups)).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&mut client, &folder).await;
        sign_in(&client, &former).await;
        let out = json!({ "commandId": CommandId::from(key()) });
        client.call_raw("lastfm.signOut", out).await.unwrap();
        drop(client);
        server.stop().await.unwrap();

        // The account in use, scrobbling, with both plays accepted.
        let fake = FakeLastfm::start("someone", vec![]);
        let (server, client) = start(&source_dir, with_lastfm(&fake, &backups)).await;
        sign_in(&client, &fake).await;
        let on = json!({ "on": true, "commandId": CommandId::from(key()) });
        client.call_raw("lastfm.setScrobbling", on).await.unwrap();
        let tracks = client
            .call::<TracksList>(&ListParams::default())
            .await
            .unwrap()
            .items;
        assert_eq!(tracks.len(), 2);
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: tracks.iter().map(|track| track.track_id).collect(),
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let library_db = source_dir.join("library.db");
        let accepted = "SELECT count(*) FROM history_delivery WHERE state = 'accepted'";
        until_counts(&library_db, accepted, 2).await;
        until_counts(
            &source_dir.join("server.db"),
            "SELECT count(*) FROM job \
            WHERE state IN ('queued', 'running', 'canceling')",
            0,
        )
        .await;
        // An earlier backup, so the verified one is a repeated backup.
        let earlier = backup(&client).await;
        drop(client);
        server.stop().await.unwrap();

        // One receipt survives the source's last start, but expires an hour
        // before the restored server starts on the system clock.
        let db = Connection::open(source_dir.join("server.db")).unwrap();
        let created = SourceClock.now_ms() - ritornel_store::jobs::RECEIPT_LIFE_MS + 3_600_000;
        assert_eq!(
            db.execute(
                "UPDATE command_receipt SET created_at_ms=?1
                 WHERE id=(SELECT min(id) FROM command_receipt)",
                [created],
            )
            .unwrap(),
            1
        );

        // A backup that failed after it, which the next one clears.
        db.execute(
            "INSERT INTO server_setting (key, value_json) VALUES ('backup.failed',
             '{\"at_ms\":5000,\"message\":\"the disk was full\"}')",
            [],
        )
        .unwrap();
        drop(db);

        // What an import and an earlier restore would have left.
        let library = Connection::open(&library_db).unwrap();
        let account = |name: &str| -> String {
            let uuid: [u8; 16] = library
                .query_row(
                    "SELECT public_uuid FROM service_account WHERE account_name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            ritornel_client::contract::Id::from_bytes(uuid).to_string()
        };
        let (someone, former_id) = (account("someone"), account("former"));
        let rev = count(&library, "SELECT rev FROM library_meta");
        let marked = count(&library, "SELECT min(id) FROM history_delivery");
        library
            .execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES
                 (?1, '{\"takenAtMs\":1000,\"sinceMs\":2000}', ?3),
                 (?2, json_object('takenAtMs', 3000, 'reconciledAtMs',
                    CAST(unixepoch('subsec') * 1000 AS INTEGER)), ?3)",
                (
                    format!("scrobbling.held_until_import.{former_id}"),
                    format!("scrobbling.restored.{someone}"),
                    rev,
                ),
            )
            .unwrap();
        library
            .execute(
                "UPDATE history_delivery SET state = 'unknown', reason_code = 'send_again',
                 detail = ?2, accepted_artist = NULL, accepted_title = NULL,
                 next_attempt_at_ms = updated_at_ms WHERE id = ?1",
                (marked, SEND_AGAIN),
            )
            .unwrap();
        drop(library);
        decide(&source_dir, shows);
        cover(&source_dir, shows);

        // The idle hub, with no Last.fm credentials, backed up and stopped.
        let mut idle = Run {
            backup_dir: Some(backups.clone()),
            ..Run::default()
        };
        idle.artwork.changes.suggested_covers = shows == Cover::Suggested;
        let (server, client) = start(&source_dir, idle).await;
        // Idle is also that the look for joins that the decision has due is over, as the
        // guide has its reader ask.
        let guide = include_str!("../../../../docs/internals/cutover.md").replace('\r', "");
        let (_, asked) = guide.split_once("```sql\n").unwrap();
        let (asked, _) = asked.split_once(";\n```").unwrap();
        assert!(asked.contains("has_looked"), "{asked}");
        let has_looked = format!("SELECT count(*) FROM ({asked}) WHERE has_looked");
        until_counts(&library_db, &has_looked, 1).await;
        let startup_scans = "SELECT count(*) FROM job WHERE kind = 'scan'
                             AND json_extract(params_json, '$.trigger') = 'start'";
        let before = count(&read_only(&source_dir.join("server.db")), startup_scans);
        let taken = backup(&client).await;
        if shows == Cover::Suggested {
            let albums = client.call::<AlbumsList>(&ListParams::default()).await;
            assert!(albums.unwrap().items[0].image_id.is_some());
        }
        drop(client);
        server.stop().await.unwrap();

        let scratch_backups = scratch.0.join("scratch-backups");
        std::fs::create_dir(&scratch_backups).unwrap();
        let restore = |dir: &Path, no_watch: bool| {
            std::fs::create_dir(dir).unwrap();
            for name in ["server.db", "library.db"] {
                std::fs::copy(taken.join(name), dir.join(name)).unwrap();
            }
            assert!(!dir.join("credential").exists());
            let mut args = vec![
                "--backup-dir",
                scratch_backups.to_str().unwrap(),
                "--no-volumes",
                "--no-media-session",
                "--no-lookups",
                "--output",
                "none",
            ];
            if no_watch {
                args.push("--no-watch");
            }
            super::process::Server::start(dir, &args)
        };

        // Control: normal startup queues a durable scan absent from the source.
        let control_dir = scratch.0.join("watching");
        let control = restore(&control_dir, false);
        until_counts(&control_dir.join("server.db"), startup_scans, before + 1).await;
        control.stop(&control_dir);

        let restored_dir = scratch.0.join("restored");
        let server = restore(&restored_dir, true);
        until_counts(
            &restored_dir.join("library.db"),
            "SELECT count(*) FROM library_meta \
            WHERE catalog_revision != projected_catalog_revision OR history_rebuild_pending",
            0,
        )
        .await;
        // The restored server answers with the credential it wrote.
        let client = ritornel_client::local::find(&restored_dir)
            .await
            .unwrap()
            .connect()
            .await
            .unwrap();
        hello(&client).await;
        let albums = client.call::<AlbumsList>(&ListParams::default()).await;
        assert_eq!(albums.unwrap().items[0].image_id.is_some(), is_in_folder);
        if shows == Cover::WithArtist {
            let artists = client.call_raw("artists.list", json!({})).await.unwrap();
            let subject =
                json!({"type":"artist_header", "artistId":artists["items"][0]["artistId"]});
            let offers = client
                .call_raw("artwork.offers", json!({"subject":subject}))
                .await
                .unwrap();
            assert_eq!(offers["inForce"], "picked");
        }
        let status = client.call::<ServerStatus>(&NoParams {}).await.unwrap();
        let watch = status.watch.unwrap();
        assert!(watch.enabled);
        assert_eq!(
            watch.off.as_deref(),
            Some("this run of the server does not watch")
        );
        drop(client);
        server.stop(&restored_dir);

        let report = ritornel_diff::on_demand(&source_dir, &restored_dir).unwrap();
        assert!(report.clean(), "{report}");
        // The copy had nothing to look for, and has not merely been stopped before it did.
        assert!(!would_look(&restored_dir));
        let has_artist = shows == Cover::WithArtist;
        let kept = |what: &str| {
            let kept = format!("SELECT count(*) FROM artwork_display WHERE {what}");
            count(&read_only(&restored_dir.join("library.db")), &kept)
        };
        assert_eq!(
            kept("override_own = 1"),
            i64::from(!matches!(shows, Cover::Automatic | Cover::Suggested))
        );
        assert_eq!(kept("image_id IS NOT NULL"), i64::from(is_in_folder));
        // What says which picture the picked cover is, is an offer of its own.
        let picks = usize::from(matches!(shows, Cover::Picked | Cover::WithArtist));
        // Of the artist there are a portrait and a header besides, and two portraits of
        // people.
        let pictures = if has_artist { 5 } else { 1 };
        let mut expected = BTreeMap::from([
            ("library.artwork_display", pictures),
            ("library.artwork_offer", pictures + picks),
            ("library.image", pictures),
            ("library.library_meta", 1),
            ("library.library_revision", 2),
            ("library.library_setting", 3),
            ("server.command_receipt", 1),
            ("server.server_setting", 2),
            ("server.service_session", 1),
            ("server.session", 2),
        ]);
        expected.extend((picks > 0).then_some(("library.artwork_lookup", picks)));
        if is_in_folder {
            expected.remove("library.artwork_display");
        }
        if shows == Cover::PickedFromFolder {
            expected.remove("library.image");
        }
        let observed: BTreeMap<_, _> = report
            .allowed()
            .iter()
            .map(|(k, &v)| (k.as_str(), v))
            .collect();
        assert_eq!(observed, expected);

        // Both history and catalog projections have rows to compare.
        let source = read_only(&library_db);
        let decided = "SELECT count(DISTINCT kind) FROM curation_decision
                       WHERE kind IN ('match_choice', 'match_refusal')";
        assert_eq!(count(&source, decided), 2);
        for table in [
            "play_event",
            "heard_artist",
            "heard_album",
            "album_play_totals",
            "listener_recording_state",
            "search_text",
            "release_identification",
        ] {
            assert!(
                count(&source, &format!("SELECT count(*) FROM {table}")) > 0,
                "{table}"
            );
        }
        // The source overwrote these two records. Only this fixture knows their old values.
        let server = read_only(&restored_dir.join("server.db"));
        let setting = |key| -> String {
            server
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key=?1",
                    [key],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let prior: ritornel_store::BackupTaken =
            serde_json::from_str(&setting("backup.last")).unwrap();
        assert_eq!(PathBuf::from(prior.path), earlier);
        assert_eq!(
            setting("backup.failed"),
            r#"{"at_ms":5000,"message":"the disk was full"}"#
        );
    })
    .await;
}
