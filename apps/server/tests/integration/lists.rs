//! Contract tests for stateless lists (`{artists,albums,tracks}.list` and
//! `.locate`), the `library` event, and covers with the media token: a real
//! server inside the test, on an invented library of its own, talked to
//! through `ritornel-client`.
//!
//! Each test of a call runs twice, joined to the dispatcher by channels in
//! memory and over a real socket ("Transport-neutral dispatcher" in
//! docs/internals/contract.md).
//! Covers here use the HTTP artwork route. The embedded satellite test in
//! `link.rs` fetches covers directly from the server.

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use ritornel_client::contract::methods::{
    AlbumsGet, AlbumsList, AlbumsLocate, ArtistsGet, ArtistsList, ArtistsLocate, LibrarySearch,
    MediaTokenCall, ServersList, TracksList, TracksLocate,
};
use ritornel_client::contract::{
    AlbumGetParams, AlbumLocateTarget, AlbumsLocateParams, ArtistGetParams, ArtistLocateTarget,
    ArtistsLocateParams, CONTRACT_VERSION, ClientKind, ErrorCode, Event, FILTER_VERSION, Filter,
    HelloParams, Id, ListParams, MEDIA_TOKEN_PARAM, NoParams, Predicate, SearchParams, SortKey,
    Topic, TrackLocateTarget, TracksLocateParams, route,
};
use ritornel_client::{Client, Credential};
use ritornel_engine::invent::{ChurnKind, Churned};
use ritornel_server::Bounds;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::support::{
    Running, Scratch, Via, bounded, invent as run_invent, on_both_transports, terminate,
};

fn scratch() -> Scratch {
    Scratch::new("ritornel-server-lists-")
}

/// Invents a library on a data directory with the server's own hidden
/// command, as a developer would.
fn invent(data_dir: &Path, root: &Path, albums: usize) {
    let albums = albums.to_string();
    run_invent(
        data_dir,
        root,
        &[
            "--albums",
            &albums,
            "--seed",
            "3",
            "--cover-min",
            "200",
            "--cover-max",
            "300",
        ],
    );
}

/// Starts a server inside the test, on an invented library of its own.
async fn start(albums: usize) -> Running {
    let scratch = scratch();
    if albums > 0 {
        invent(&scratch.data_dir(), &scratch.root(), albums);
    }
    Running::on_scratch(scratch, Bounds::default())
        .await
        .with_client_name("lists-test")
}

fn step(running: &Running, kind: ChurnKind) -> Churned {
    running.server.invent_step(kind).unwrap()
}

fn list_params(
    sort: Option<SortKey>,
    window: Option<(u64, u64)>,
    include_sections: Option<bool>,
) -> ListParams {
    let (offset, limit) = window.map_or((0, None), |(offset, limit)| (offset, Some(limit)));
    ListParams {
        sort,
        offset,
        limit,
        include_sections,
        ..ListParams::default()
    }
}

fn refused<T: std::fmt::Debug>(answer: Result<T, ritornel_client::Error>) -> ErrorCode {
    match answer {
        Err(ritornel_client::Error::Call(error)) => error.data.code,
        other => panic!("expected an error from the server, and got {other:?}"),
    }
}

async fn all_albums(client: &Client) -> Vec<ritornel_client::contract::AlbumTile> {
    let mut items = Vec::new();
    let mut offset = 0;
    loop {
        let page = client
            .call::<AlbumsList>(&list_params(None, Some((offset, 500)), None))
            .await
            .unwrap();
        assert_eq!(page.offset, offset);
        if page.items.is_empty() {
            assert_eq!(items.len() as u64, page.total);
            break;
        }
        offset += page.items.len() as u64;
        items.extend(page.items);
        if (items.len() as u64) >= page.total {
            break;
        }
    }
    items
}

on_both_transports! {
    stateless_list_pages_match_snapshot_catalog_revision
    sections_are_letters_years_or_stretches_of_time
    a_row_is_found_by_its_id_and_by_the_start_of_its_name
    text_matches_ignoring_case_and_accents_and_short_text_a_word_start
    a_filter_by_artist_gives_their_records
    write_notifies_library_subscribers_with_catalog_revision
    merged_rows_leave_stateless_lists
    a_server_with_no_library_has_no_lists
    the_media_token_is_the_same_for_the_session
}

async fn stateless_list_pages_match_snapshot_catalog_revision(via: Via) {
    let running = start(40).await;
    let client = running.greeted(via).await;
    {
        let first = client
            .call::<ArtistsList>(&list_params(None, Some((0, 10)), None))
            .await
            .unwrap();
        assert!(first.total > 10);
        assert_eq!(first.items.len(), 10);
        assert_eq!(first.offset, 0);
        assert!(first.sections.is_none());
        let last = client
            .call::<ArtistsList>(&list_params(None, Some((first.total - 3, 10)), None))
            .await
            .unwrap();
        assert_eq!(last.items.len(), 3);
        let past = client
            .call::<ArtistsList>(&list_params(None, Some((first.total + 5, 10)), None))
            .await
            .unwrap();
        assert_eq!((past.offset, past.items.len()), (first.total, 0));
        let again = client
            .call::<ArtistsList>(&list_params(None, Some((0, 10)), None))
            .await
            .unwrap();
        assert_eq!(again.items, first.items);
        assert_eq!(again.catalog_revision, first.catalog_revision);
        assert_eq!(
            refused(
                client
                    .call::<ArtistsList>(&list_params(None, Some((0, 501)), None))
                    .await
            ),
            ErrorCode::Invalid
        );
    }
    {
        let first = client
            .call::<AlbumsList>(&list_params(None, Some((0, 10)), None))
            .await
            .unwrap();
        assert!(first.total > 10);
        assert_eq!(first.items.len(), 10);
        let last = client
            .call::<AlbumsList>(&list_params(None, Some((first.total - 3, 10)), None))
            .await
            .unwrap();
        assert_eq!(last.items.len(), 3);
        let past = client
            .call::<AlbumsList>(&list_params(None, Some((first.total + 5, 10)), None))
            .await
            .unwrap();
        assert_eq!((past.offset, past.items.len()), (first.total, 0));
        assert_eq!(
            refused(
                client
                    .call::<AlbumsList>(&list_params(None, Some((0, 501)), None))
                    .await
            ),
            ErrorCode::Invalid
        );
    }
    {
        let first = client
            .call::<TracksList>(&list_params(None, Some((0, 10)), None))
            .await
            .unwrap();
        assert!(first.total > 10);
        assert_eq!(first.items.len(), 10);
        let last = client
            .call::<TracksList>(&list_params(None, Some((first.total - 3, 10)), None))
            .await
            .unwrap();
        assert_eq!(last.items.len(), 3);
        let past = client
            .call::<TracksList>(&list_params(None, Some((first.total + 5, 10)), None))
            .await
            .unwrap();
        assert_eq!((past.offset, past.items.len()), (first.total, 0));
        assert_eq!(
            refused(
                client
                    .call::<TracksList>(&list_params(None, Some((0, 501)), None))
                    .await
            ),
            ErrorCode::Invalid
        );
    }
    // Tiles say what they are and how many versions they have.
    let tiles = all_albums(&client).await;
    for tile in &tiles {
        assert!(tile.title.is_some() && tile.track_count > 0 && tile.version_count >= 1);
    }
    // A sort the collection does not take is refused.
    assert_eq!(
        refused(
            client
                .call::<ArtistsList>(&list_params(Some(SortKey::Year), None, None))
                .await
        ),
        ErrorCode::Invalid
    );
}

async fn sections_are_letters_years_or_stretches_of_time(via: Via) {
    let running = start(60).await;
    let client = running.greeted(via).await;
    let check_letters = |sections: Vec<ritornel_client::contract::Section>, label: &str| {
        let labels: Vec<&str> = sections.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(sections[0].index, 0, "{label}");
        assert!(
            sections
                .windows(2)
                .all(|pair| pair[0].index < pair[1].index)
        );
        for l in &labels {
            assert!(
                *l == "#" || (l.len() == 1 && l.chars().all(|c| c.is_ascii_uppercase())),
                "{l}"
            );
        }
        let mut sorted = labels.clone();
        sorted.sort_by_key(|l| (*l == "#", l.to_string()));
        assert_eq!(labels, sorted, "{label}");
    };
    check_letters(
        client
            .call::<ArtistsList>(&list_params(Some(SortKey::Name), Some((0, 0)), Some(true)))
            .await
            .unwrap()
            .sections
            .unwrap(),
        "artists name",
    );
    for sort in [SortKey::Artist, SortKey::Title] {
        check_letters(
            client
                .call::<AlbumsList>(&list_params(Some(sort.clone()), Some((0, 0)), Some(true)))
                .await
                .unwrap()
                .sections
                .unwrap(),
            &format!("albums {sort:?}"),
        );
    }
    for sort in [SortKey::Title, SortKey::Album] {
        check_letters(
            client
                .call::<TracksList>(&list_params(Some(sort.clone()), Some((0, 0)), Some(true)))
                .await
                .unwrap()
                .sections
                .unwrap(),
            &format!("tracks {sort:?}"),
        );
    }
    // By year: years, newest first.
    let by_year = client
        .call::<AlbumsList>(&list_params(
            Some(SortKey::Year),
            Some((0, 500)),
            Some(true),
        ))
        .await
        .unwrap();
    let sections = by_year.sections.unwrap();
    let years: Vec<i64> = sections
        .iter()
        .map(|section| section.label.parse().unwrap())
        .collect();
    assert!(years.windows(2).all(|pair| pair[0] > pair[1]), "{years:?}");
    for section in &sections {
        let tile = &by_year.items[section.index as usize];
        assert_eq!(tile.year.unwrap().to_string(), section.label);
    }
    // By when they came in: stretches of time, the newest first.
    let added = client
        .call::<AlbumsList>(&list_params(Some(SortKey::Added), Some((0, 0)), Some(true)))
        .await
        .unwrap();
    let sections = added.sections.unwrap();
    assert!(!sections.is_empty());
    let first = sections[0].label.as_str();
    assert!(
        ["This week", "The last few weeks"].contains(&first)
            || first.parse::<i64>().is_ok()
            || first.ends_with("ber")
            || first.ends_with('y')
            || first.chars().all(char::is_alphabetic),
        "{first}"
    );
}

async fn a_row_is_found_by_its_id_and_by_the_start_of_its_name(via: Via) {
    let running = start(60).await;
    let client = running.greeted(via).await;
    let page = client
        .call::<AlbumsList>(&list_params(Some(SortKey::Title), Some((0, 500)), None))
        .await
        .unwrap();
    let tile = &page.items[17];
    let located = client
        .call::<AlbumsLocate>(&AlbumsLocateParams {
            text: None,
            filter: None,
            sort: Some(SortKey::Title),
            as_of_at_ms: None,
            target: AlbumLocateTarget::Album { album: tile.album },
        })
        .await
        .unwrap();
    assert_eq!(located.index, Some(17));
    assert_eq!(located.total, page.total);
    assert_eq!(located.catalog_revision, page.catalog_revision);
    // An ID not in the collection returns index: None.
    let missing = client
        .call::<AlbumsLocate>(&AlbumsLocateParams {
            text: None,
            filter: None,
            sort: Some(SortKey::Title),
            as_of_at_ms: None,
            target: AlbumLocateTarget::Album {
                album: ritornel_client::contract::AlbumRef::ReleaseGroup {
                    id: Id::from_bytes([9; 16]).into(),
                },
            },
        })
        .await
        .unwrap();
    assert_eq!(missing.index, None);
    // The start of a title, typed as a person would.
    let title = tile.title.clone().unwrap();
    let typed: String = title
        .trim_start_matches("The ")
        .chars()
        .take(3)
        .collect::<String>()
        .to_lowercase();
    let located = client
        .call::<AlbumsLocate>(&AlbumsLocateParams {
            text: None,
            filter: None,
            sort: Some(SortKey::Title),
            as_of_at_ms: None,
            target: AlbumLocateTarget::Prefix {
                text: typed.clone(),
            },
        })
        .await
        .unwrap();
    let at = located.index.unwrap() as usize;
    assert!(at <= 17, "{typed} at {at}");
    let found = page.items[at].title.clone().unwrap().to_lowercase();
    assert!(
        found.trim_start_matches("the ").starts_with(&typed),
        "{found} for {typed}"
    );
    // Artists and tracks locate too.
    let artist = &client
        .call::<ArtistsList>(&list_params(None, Some((0, 20)), None))
        .await
        .unwrap()
        .items[5];
    assert_eq!(
        client
            .call::<ArtistsLocate>(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_at_ms: None,
                target: ArtistLocateTarget::Artist {
                    artist_id: artist.artist_id,
                },
            })
            .await
            .unwrap()
            .index,
        Some(5)
    );
    let track = &client
        .call::<TracksList>(&list_params(None, Some((0, 20)), None))
        .await
        .unwrap()
        .items[7];
    assert_eq!(
        client
            .call::<TracksLocate>(&TracksLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_at_ms: None,
                target: TrackLocateTarget::Track {
                    track_id: track.track_id,
                },
            })
            .await
            .unwrap()
            .index,
        Some(7)
    );
}

/// Text folded as the server folds it, for checking what it found.
fn folded(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'á' | 'à' | 'å' | 'ä' => 'a',
            'é' | 'è' | 'É' => 'e',
            'í' | 'î' => 'i',
            'ó' | 'ö' | 'ø' => 'o',
            'ć' => 'c',
            other => other,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

async fn text_matches_ignoring_case_and_accents_and_short_text_a_word_start(via: Via) {
    let running = start(150).await;
    let client = running.greeted(via).await;
    // An artist with an accent in their name.
    let artists = client
        .call::<ArtistsList>(&list_params(None, Some((0, 500)), None))
        .await
        .unwrap();
    let accented = artists
        .items
        .iter()
        .filter_map(|artist| artist.name.clone())
        .find(|name| name.chars().any(|c| "éèÉåäöøćíî".contains(c)))
        .expect("an invented artist with an accent");
    let word = accented
        .split(' ')
        .find(|word| word.chars().any(|c| "éèÉåäöøćíî".contains(c)) && word.chars().count() >= 3)
        .unwrap_or(&accented)
        .to_owned();
    // Typed without its accent and in capitals, it finds their songs.
    let typed = folded(&word).to_uppercase();
    let query = |text: &str| ListParams {
        text: Some(text.to_owned()),
        limit: Some(500),
        ..ListParams::default()
    };
    let found = client.call::<TracksList>(&query(&typed)).await.unwrap();
    assert!(found.total > 0, "{typed}");
    for song in &found.items {
        let haystack = folded(&format!(
            "{} {} {}",
            song.title.as_deref().unwrap_or_default(),
            song.artist_credit
                .as_ref()
                .map_or("", |credit| credit.text.as_str()),
            song.album_title.as_deref().unwrap_or_default()
        ));
        assert!(haystack.contains(&folded(&word)), "{haystack} for {typed}");
    }
    // One and two characters match the start of a word, and nothing else.
    for typed in ["s", "Ro"] {
        let found = client.call::<TracksList>(&query(typed)).await.unwrap();
        assert!(found.total > 0, "{typed}");
        let needle = typed.to_lowercase();
        for song in &found.items {
            let haystack = folded(&format!(
                "{} {} {}",
                song.title.as_deref().unwrap_or_default(),
                song.artist_credit
                    .as_ref()
                    .map_or("", |credit| credit.text.as_str()),
                song.album_title.as_deref().unwrap_or_default()
            ));
            assert!(
                haystack
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w.starts_with(&needle)),
                "{haystack} for {typed}"
            );
        }
    }
    // Text that matches nothing is an empty page, not an error.
    let none = client.call::<TracksList>(&query("zzqqxxzz")).await.unwrap();
    assert_eq!(none.total, 0);
}

async fn a_filter_by_artist_gives_their_records(via: Via) {
    let running = start(80).await;
    let client = running.greeted(via).await;
    let artists = client
        .call::<ArtistsList>(&list_params(None, Some((0, 500)), None))
        .await
        .unwrap();
    let busiest = artists
        .items
        .iter()
        .max_by_key(|artist| artist.album_count)
        .unwrap()
        .clone();
    let params = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::ByArtist {
                artist_id: busiest.artist_id,
            },
        }),
        limit: Some(100),
        ..ListParams::default()
    };
    let theirs = client.call::<AlbumsList>(&params).await.unwrap();
    assert_eq!(theirs.total, busiest.album_count);
    for tile in &theirs.items {
        assert!(
            tile.artist_credit
                .as_ref()
                .unwrap()
                .artist_ids
                .contains(&busiest.artist_id)
        );
    }
    // A filter the artists list does not take, and a filter from a later
    // version of the language.
    assert_eq!(
        refused(client.call::<ArtistsList>(&params).await),
        ErrorCode::Invalid
    );
    let mut later = params.clone();
    later.filter.as_mut().unwrap().version = FILTER_VERSION + 1;
    assert_eq!(
        refused(client.call::<AlbumsList>(&later).await),
        ErrorCode::Unsupported
    );
}

async fn write_notifies_library_subscribers_with_catalog_revision(via: Via) {
    let running = start(30).await;
    let mut client = running.greeted(via).await;
    client.subscribe(&[Topic::Library]).await.unwrap();
    let before = client
        .call::<AlbumsList>(&list_params(None, Some((0, 10)), None))
        .await
        .unwrap();
    assert!(matches!(
        step(&running, ChurnKind::Change),
        Churned::Changed(_)
    ));

    let mut library = Vec::new();
    while library.is_empty() {
        match client.next_event().await.unwrap().unwrap() {
            Event::Library(event) => library.push(event),
            Event::Servers(_)
            | Event::Jobs(_)
            | Event::Playback(_)
            | Event::Progress(_)
            | Event::Players
            | Event::Lookups
            | Event::Devices(_)
            | Event::Discs(_)
            | Event::Queue(_)
            | Event::Unrecognized => {}
        }
    }
    assert_eq!(library.len(), 1);
    // Churning tags changes what is shown, and nothing else.
    assert_eq!(
        library[0].changed,
        [ritornel_client::contract::LibraryChange::Metadata]
    );
    let after = client
        .call::<AlbumsList>(&list_params(None, Some((0, 10)), None))
        .await
        .unwrap();
    assert!(after.catalog_revision > before.catalog_revision);
    assert_eq!(library[0].catalog_revision, after.catalog_revision);
    assert_eq!(library[0].library_revision, after.library_revision);

    let album_page = client
        .call::<AlbumsGet>(&AlbumGetParams {
            album: after.items[0].album,
        })
        .await
        .unwrap();
    assert_eq!(album_page.catalog_revision, after.catalog_revision);
    let artists = client
        .call::<ArtistsList>(&list_params(None, Some((0, 1)), None))
        .await
        .unwrap();
    let artist_page = client
        .call::<ArtistsGet>(&ArtistGetParams {
            artist_id: artists.items[0].artist_id,
        })
        .await
        .unwrap();
    assert_eq!(artist_page.catalog_revision, after.catalog_revision);
    let searched = client
        .call::<LibrarySearch>(&SearchParams {
            text: "a".into(),
            limit: Some(5),
        })
        .await
        .unwrap();
    assert_eq!(searched.catalog_revision, after.catalog_revision);
    // Nothing else is waiting.
    client.call::<ServersList>(&NoParams {}).await.unwrap();
    assert!(client.try_next_event().is_none());

    // An unsubscribed session is told nothing.
    let mut quiet = running.greeted(via).await;
    step(&running, ChurnKind::Change);
    quiet.call::<ServersList>(&NoParams {}).await.unwrap();
    assert!(quiet.try_next_event().is_none());
}

async fn merged_rows_leave_stateless_lists(via: Via) {
    let running = start(40).await;
    let client = running.greeted(via).await;
    let before = client
        .call::<TracksList>(&list_params(None, Some((0, 500)), None))
        .await
        .unwrap();
    assert_eq!(step(&running, ChurnKind::Merge), Churned::Merged);
    let after = client
        .call::<TracksList>(&list_params(None, Some((0, 500)), None))
        .await
        .unwrap();
    assert!(after.total <= before.total);
    assert!(after.catalog_revision > before.catalog_revision);
}

async fn a_server_with_no_library_has_no_lists(via: Via) {
    let running = start(0).await;
    let client = running.greeted(via).await;
    match client
        .call::<ArtistsList>(&list_params(None, None, None))
        .await
    {
        Err(ritornel_client::Error::Call(error)) => {
            assert_eq!(error.data.code, ErrorCode::Unavailable);
            assert_eq!(error.data.details["reason"], "no_library");
        }
        other => panic!("{other:?}"),
    }
}

async fn the_media_token_is_the_same_for_the_session(via: Via) {
    let running = start(5).await;
    let client = running.greeted(via).await;
    let token = client
        .call::<MediaTokenCall>(&NoParams {})
        .await
        .unwrap()
        .token;
    assert_eq!(token.expose().len(), 64);
    assert_eq!(
        client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token,
        token
    );
    let other = running.greeted(via).await;
    assert_ne!(
        other
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token,
        token
    );
}

// ---------------------------------------------------------------- covers

/// What an HTTP request was answered with.
struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

/// Sends one HTTP request with these headers and reads the whole answer.
async fn request(
    endpoint: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Answer {
    let mut stream = TcpStream::connect(endpoint).await.unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: {endpoint}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8_lossy(&answer[..split]).into_owned();
    let status = head[9..12].parse().unwrap();
    Answer {
        status,
        head,
        body: answer[split + 4..].to_vec(),
    }
}

/// Sends one GET with these headers and reads the whole answer.
async fn get(endpoint: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Answer {
    request(endpoint, "GET", path, headers).await
}

/// The art IDs of the first album tiles that have one.
async fn arts(client: &Client) -> Vec<String> {
    client
        .call::<AlbumsList>(&list_params(None, Some((0, 100)), None))
        .await
        .unwrap()
        .items
        .iter()
        .filter_map(|tile| tile.image_id.map(|art| art.to_string()))
        .collect()
}

fn art(art: &str, size: u32, token: Option<&str>) -> String {
    match token {
        Some(token) => format!("{}/{art}/{size}?{MEDIA_TOKEN_PARAM}={token}", route::IMAGES),
        None => format!("{}/{art}/{size}", route::IMAGES),
    }
}

#[tokio::test]
async fn a_cover_is_served_at_a_size_with_immutable_headers_and_kept_for_next_time() {
    bounded(async {
        let running = start(10).await;
        let client = running.greeted(Via::Socket).await;
        let token = client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token
            .into_inner();
        let arts = arts(&client).await;
        let first = &arts[0];

        let answer = get(running.endpoint(), &art(first, 128, Some(&token)), &[]).await;
        assert_eq!(answer.status, 200, "{}", answer.head);
        let head = answer.head.to_lowercase();
        assert!(head.contains("content-type: image/jpeg"), "{head}");
        assert!(
            head.contains("cache-control: private, max-age=31536000, immutable"),
            "{head}"
        );
        let decoded = image_size(&answer.body);
        assert_eq!(decoded.0.max(decoded.1), 128);
        // It is in the cache now, and a second visit is served from there,
        // even with its source gone.
        // The cache names a cover by its bare UUID.
        let image: ritornel_client::contract::ImageId = first.parse().unwrap();
        let bare = ritornel_client::contract::Id::from(image);
        let cached = running
            .scratch
            .data_dir()
            .join(format!("cache/covers/{bare}-128.jpg"));
        assert_eq!(std::fs::read(&cached).unwrap(), answer.body);
        std::fs::remove_dir_all(running.scratch.root()).unwrap();
        let again = get(running.endpoint(), &art(first, 128, Some(&token)), &[]).await;
        assert_eq!((again.status, again.body), (200, answer.body));
        // A size not in the descriptor, an art ID that is not one, and one
        // whose files are gone are not found.
        for path in [
            art(first, 100, Some(&token)),
            art("nonsense", 128, Some(&token)),
            art(&arts[1], 128, Some(&token)),
        ] {
            assert_eq!(
                get(running.endpoint(), &path, &[]).await.status,
                404,
                "{path}"
            );
        }
        // The credential in a header reads covers too, and HEAD matches GET
        // headers with an empty body for both media tokens and bearer auth.
        let bearer = format!("Bearer {}", running.token());
        let by_header = get(
            running.endpoint(),
            &art(first, 128, None),
            &[("Authorization", &bearer)],
        )
        .await;
        assert_eq!(by_header.status, 200);
        for (path, headers) in [
            (art(first, 128, Some(&token)), vec![]),
            (
                art(first, 128, None),
                vec![("Authorization", bearer.as_str())],
            ),
        ] {
            let head_answer = request(running.endpoint(), "HEAD", &path, &headers).await;
            assert_eq!(head_answer.status, 200, "{path}");
            assert!(head_answer.body.is_empty(), "{path}");
            let lower = head_answer.head.to_lowercase();
            assert!(lower.contains("content-type: image/jpeg"), "{lower}");
            assert!(
                lower.contains("cache-control: private, max-age=31536000, immutable"),
                "{lower}"
            );
            assert!(
                lower.contains(&format!("content-length: {}", by_header.body.len())),
                "{lower}"
            );
        }
    })
    .await;
}

/// The width and height of a JPEG.
fn image_size(jpeg: &[u8]) -> (u32, u32) {
    // The first start-of-frame marker holds them.
    let mut at = 2;
    while at + 9 < jpeg.len() {
        let (marker, length) = (
            jpeg[at + 1],
            u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]),
        );
        if (0xc0..=0xc2).contains(&marker) {
            let height = u16::from_be_bytes([jpeg[at + 5], jpeg[at + 6]]);
            let width = u16::from_be_bytes([jpeg[at + 7], jpeg[at + 8]]);
            return (u32::from(width), u32::from(height));
        }
        at += 2 + usize::from(length);
    }
    panic!("not a JPEG");
}

#[tokio::test]
async fn a_cover_needs_the_media_token_and_the_token_opens_nothing_else() {
    bounded(async {
        let running = start(5).await;
        let client = running.greeted(Via::Socket).await;
        let token = client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token
            .into_inner();
        let first = arts(&client).await.remove(0);
        let endpoint = running.endpoint();
        // No token, a wrong one, and the session token in its place.
        let wrong = "0".repeat(64);
        for path in [
            art(&first, 64, None),
            art(&first, 64, Some(&wrong)),
            art(&first, 64, Some(&running.token())),
        ] {
            assert_eq!(get(endpoint, &path, &[]).await.status, 401, "{path}");
        }
        assert_eq!(
            get(endpoint, &art(&first, 64, Some(&token)), &[])
                .await
                .status,
            200
        );
        // The media token opens no other route.
        for path in [
            format!("{}?{MEDIA_TOKEN_PARAM}={token}", route::HEALTH),
            format!("{}?{MEDIA_TOKEN_PARAM}={token}", route::WS),
            format!("{}?ticket={token}", route::WS),
            format!("/v1/nothing?{MEDIA_TOKEN_PARAM}={token}"),
        ] {
            assert_eq!(get(endpoint, &path, &[]).await.status, 401, "{path}");
        }
        let in_header = format!("Bearer {token}");
        assert_eq!(
            get(endpoint, route::HEALTH, &[("Authorization", &in_header)])
                .await
                .status,
            401
        );
        // It ends with its session, once the server has seen the socket
        // close.
        drop(client);
        while get(endpoint, &art(&first, 64, Some(&token)), &[])
            .await
            .status
            != 401
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn neither_the_media_token_nor_a_cover_url_is_in_the_log_at_its_most_verbose() {
    bounded(async {
        let scratch = scratch();
        invent(&scratch.data_dir(), &scratch.root(), 8);
        let mut child = Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
            .env("RITORNEL_NO_VOLUMES", "1")
            .env("RITORNEL_NO_LOOKUPS", "1")
            .arg("serve")
            .arg("--data-dir")
            .arg(scratch.data_dir())
            .args(["--listen", "127.0.0.1:0", "--log-level", "trace"])
            .env_remove("RITORNEL_DATA_DIR")
            .env_remove("RITORNEL_LISTEN")
            .env_remove("RITORNEL_LOG_LEVEL")
            .env_remove("RITORNEL_BACKUP_DIR")
            .env_remove("RITORNEL_NAME")
            .env_remove("RITORNEL_VOLUME_CURVE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let found = loop {
            if let Ok(server) = ritornel_client::local::find(&scratch.data_dir()).await {
                break server;
            }
            if let Some(ended) = child.try_wait().unwrap() {
                let mut said = Vec::new();
                if let Some(mut stderr) = child.stderr.take() {
                    std::io::Read::read_to_end(&mut stderr, &mut said).unwrap();
                }
                let said = String::from_utf8_lossy(&said);
                panic!("the server ended before it was found, with {ended}: {said}");
            }
            // sleep: between looks while it starts; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let token = std::fs::read_to_string(scratch.data_dir().join("credential")).unwrap();
        let client = Client::connect(found.endpoint, &Credential::new(token.trim()))
            .await
            .unwrap();
        client
            .hello(&HelloParams {
                presence: None,
                name: "lists-test".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        let media = client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token
            .into_inner();
        let arts = arts(&client).await;
        for (index, id) in arts.iter().enumerate() {
            // Made, then from the cache, and one refused.
            let size = if index % 2 == 0 { 64 } else { 96 };
            assert_eq!(
                get(found.endpoint, &art(id, size, Some(&media)), &[])
                    .await
                    .status,
                200
            );
            assert_eq!(
                get(found.endpoint, &art(id, size, Some(&media)), &[])
                    .await
                    .status,
                200
            );
        }
        let refused = "f".repeat(64);
        assert_eq!(
            get(found.endpoint, &art(&arts[0], 64, Some(&refused)), &[])
                .await
                .status,
            401
        );
        drop(client);
        terminate(child.id());
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "the server ended with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let mut written = String::from_utf8_lossy(&output.stdout).into_owned();
        written.push_str(&String::from_utf8_lossy(&output.stderr));
        for file in std::fs::read_dir(scratch.data_dir().join("logs")).unwrap() {
            written.push_str(&std::fs::read_to_string(file.unwrap().path()).unwrap());
        }
        // The log was written at its most verbose, and saw covers made.
        assert!(written.contains("\"level\":\"debug\""), "{written}");
        assert!(written.contains("made a cover"), "{written}");
        for (what, secret) in [
            ("the media token", media.as_str()),
            ("the refused token", refused.as_str()),
            ("the credential", token.trim()),
        ] {
            assert!(!written.contains(secret), "{what} was written");
        }
        for part in [format!("{MEDIA_TOKEN_PARAM}="), "/v1/images".to_owned()] {
            assert!(!written.contains(&part), "{part}");
        }
    })
    .await;
}
