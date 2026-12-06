//! The player's calls and events through `ritornel-client`: a real server
//! in the test process whose player renders to the null output, which
//! makes no sound and opens no device. See "Commands, playback, and jobs" and
//! "Events and subscriptions" in docs/internals/contract.md.
//!
//! Nothing here sleeps: a test waits for an answer or an event, and is cut
//! off with a message if it has not finished in [`WAIT`].

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    AlbumsGet, HistoryRecent, LibraryCreate, LibraryScan, LibrarySetRating, ListClose, ListOpen,
    PlaybackGet, PlaybackPause, PlaybackPlay, PlaybackResume, PlaybackSet, PlaybackSkip,
    PlaybackStop, QueueEdit, QueueWindow, SourcesAdd, SourcesItems,
};
use ritornel_client::contract::{
    AlbumGetParams, AlbumRef, CONTRACT_VERSION, ClientKind, ErrorCode, Event, HelloParams,
    HistoryRecentParams, Id, LibraryCreateParams, ListKind, ListOpenParams, OutputProblemReason,
    PlaySource, PlaybackCommandParams, PlaybackGetParams, PlaybackPlayParams, PlaybackSetParams,
    PlaybackSkipParams, PlaybackStatus, Query, QueueAddParams, QueueClearParams, QueueEditParams,
    QueueOrder, QueuePlace, QueueRemoveParams, QueueWindowParams, RatingSetParams, Repeat, Row,
    ScanStartParams, SkipDirection, SongRow, SourcesAddParams, SourcesItemsParams, TokenRole,
    Topic, ViewParams, Window, capability,
};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_playback::{AudioRenderer, OutputOpener, RenderError};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};

use super::support::{Scratch, WAIT, album, key};

fn scratch() -> Scratch {
    Scratch::new("ritornel-playback-")
}

/// Starts a server with a player on the null output, a hundred times real
/// time, and returns a client with a full session that has said hello.
async fn server(scratch: &Scratch) -> (Server, Client) {
    server_at(scratch, 100).await
}

/// As [`server`], at `speed` times real time.
async fn server_at(scratch: &Scratch, speed: u32) -> (Server, Client) {
    let run = Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed }),
            ..PlaybackRun::default()
        },
        ..Run::default()
    };
    let server = Server::start_run(
        HeldDir::take(scratch.0.join("data")).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        run,
    )
    .await
    .unwrap();
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    let descriptor = client
        .hello(&HelloParams {
            presence: None,
            name: "playback-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    assert!(
        descriptor
            .server
            .capabilities
            .contains(&capability::PLAYBACK.to_owned())
    );
    (server, client)
}

/// Creates the library and scans the folder into it, and waits for the
/// scan to end.
async fn scanned(client: &mut Client, folder: &Path) {
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    scan_music(client, folder).await;
}

async fn scan_music(client: &mut Client, folder: &Path) {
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

#[tokio::test]
async fn a_picture_folder_does_not_hide_tracks_in_a_music_folder() {
    for pictures_first in [true, false] {
        let scratch = scratch();
        let (_server, mut client) = server_at(&scratch, 4).await;
        let music = album(&scratch);
        let parent = music.parent().unwrap();
        std::fs::write(parent.join("index.json"), r#"{"format":1,"artists":[]}"#).unwrap();
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let pictures = ritornel_contract::ImportImagesParams {
            command_id: key().into(),
            name: "portraits".into(),
            path: parent.display().to_string(),
        };
        if pictures_first {
            client
                .call::<ritornel_contract::methods::ImagesImport>(&pictures)
                .await
                .unwrap();
        }
        scan_music(&mut client, &music).await;
        if !pictures_first {
            client
                .call::<ritornel_contract::methods::ImagesImport>(&pictures)
                .await
                .unwrap();
        }
        let tracks = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: music.display().to_string(),
            })
            .await
            .unwrap();
        assert_eq!(tracks.tracks.len(), 3);
        for folder in [parent, &music.join("Tin Weather")] {
            let err = client
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: key().into(),
                    name: "other".to_owned(),
                    path: folder.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, ritornel_client::Error::Call(ref e) if e.data.code == ErrorCode::Invalid && e.message.contains(music.to_str().unwrap())),
                "{err}"
            );
        }
        let alias = music.join("Tin Weather").join("..");
        let err = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: alias.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ritornel_client::Error::Call(ref e) if e.data.code == ErrorCode::Conflict)
        );
        std::fs::create_dir(parent.join("sibling")).unwrap();
        let sibling = music.join("..").join("sibling");
        client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "sibling".to_owned(),
                path: sibling.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_album_plays_to_its_end_and_the_player_says_so_on_its_topics() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        // Four times real time: the album is over in well under a second.
        let (server, mut client) = server_at(&scratch, 4).await;
        let folder = album(&scratch);

        // Nothing to play before there is a library.
        let empty = client.call::<PlaybackGet>(&PlaybackGetParams::default()).await.unwrap();
        assert_eq!(empty.status, PlaybackStatus::Stopped);
        assert_eq!(empty.output.name, "null");
        scanned(&mut client, &folder).await;

        let tracks = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: folder.join("Tin Weather").to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        assert_eq!(tracks.len(), 3);
        // Played as a person reads the album: in disc and track order. The
        // fixtures all claim to be track 2 of one disc, so the files' order
        // decides.
        let refused = client
            .call::<SourcesItems>(&SourcesItemsParams {
                // Absolute on every system, and under none of its roots.
                path: std::env::temp_dir()
                    .join("not-a-root")
                    .to_str()
                    .unwrap()
                    .to_owned(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(refused, ritornel_client::Error::Call(ref error) if error.data.code == ErrorCode::NotFound),
            "{refused:?}"
        );

        client
            .subscribe(&[Topic::Playback, Topic::Queue, Topic::Progress])
            .await
            .unwrap();
        let first = key();
        let played = client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: first.into(),
                source: PlaySource::Tracks {
                    track_ids: tracks.iter().map(|track| track.track_id).collect(),
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        assert_eq!(played.receipt.command_id, first.into());
        assert_eq!(played.queue_revision, 1);
        let window = client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!((window.total, window.queue_revision), (3, 1));
        assert_eq!(window.entries[0].entry_id, played.entry_id.unwrap());

        // The queue changed, the player played, and the album ended. An
        // event says the state as it is when sent, so a track can begin and
        // end between two when the machine is slow: those said are in the
        // queue's order, from the first to the last, and history below has
        // every one.
        let ids: Vec<_> = window.entries.iter().map(|entry| entry.entry_id).collect();
        let (mut queue_events, mut entries) = (0, Vec::new());
        loop {
            match client.next_event().await.unwrap().unwrap() {
                Event::Queue(_) => queue_events += 1,
                Event::Playback(event) => {
                    if let Some(entry) = event.state.entry_id
                        && entries.last() != Some(&entry)
                    {
                        entries.push(entry);
                    }
                    if event.state.status == PlaybackStatus::Stopped
                        && entries.last() == ids.last()
                    {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(queue_events >= 1);
        let places: Vec<Option<usize>> = entries
            .iter()
            .map(|entry| ids.iter().position(|id| id == entry))
            .collect();
        assert_eq!(places.first(), Some(&Some(0)), "{places:?}");
        assert!(places.is_sorted() && !places.contains(&None), "{places:?}");

        // Sent again, the play command is answered from its receipt and
        // starts nothing.
        let again = client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: first.into(),
                source: PlaySource::Tracks {
                    track_ids: tracks.iter().map(|track| track.track_id).collect(),
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        assert_eq!(again, played);
        let state = client.call::<PlaybackGet>(&PlaybackGetParams::default()).await.unwrap();
        assert_eq!(state.status, PlaybackStatus::Stopped);

        // A skip from an entry the player has left changes nothing.
        let skipped = client
            .call::<PlaybackSkip>(&PlaybackSkipParams {
                player_id: None,
                command_id: key().into(),
                from_entry_id: ids[0],
                direction: SkipDirection::Next,
            })
            .await
            .unwrap();
        assert_eq!(skipped.entry_id, Some(Into::into(ids[2])));
        client
            .call::<PlaybackPause>(&PlaybackCommandParams {
                player_id: None,
                command_id: key().into(),
            })
            .await
            .unwrap();

        // Every listen reached history: three plays, each half a second of
        // a half-second track, none of which counts.
        let recent = loop {
            let recent = client
                .call::<HistoryRecent>(&HistoryRecentParams {
                    limit: None,
                    before: None,
                })
                .await
                .unwrap();
            if recent.undelivered == 0 && recent.plays.len() == 3 {
                break recent;
            }
            tokio::task::yield_now().await;
        };
        for play in &recent.plays {
            assert_eq!(play.ms_played, Some(500));
            assert!(!play.counts);
            assert_eq!(play.listens.len(), 1);
            assert_eq!(play.clock_basis, "hub_age");
        }
        // Read two at a time: a full page says where the next begins, and
        // the last says nothing more.
        let first_page = client
            .call::<HistoryRecent>(&HistoryRecentParams {
                limit: Some(2),
                before: None,
            })
            .await
            .unwrap();
        let next = first_page.next.unwrap();
        assert_eq!(next.play_id, recent.plays[1].play_id);
        let second_page = client
            .call::<HistoryRecent>(&HistoryRecentParams {
                limit: Some(2),
                before: Some(next),
            })
            .await
            .unwrap();
        assert_eq!(second_page.plays, recent.plays[2..]);
        assert_eq!(second_page.next, None);
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_file_replaced_after_the_scan_is_not_played_under_the_identity_the_scan_gave_the_old_one()
{
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let (server, mut client) = server(&scratch).await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let tracks = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: folder.join("Tin Weather").to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;

        // Another song takes the first file's place, as a tagger or a copy
        // would put it there, and nothing has read it since.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let first = folder.join("Tin Weather/01.flac");
        let incoming = folder.join("Tin Weather/.01.flac.part");
        std::fs::copy(fixtures.join("b.flac"), &incoming).unwrap();
        std::fs::rename(&incoming, &first).unwrap();

        let played = client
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
        assert_eq!(played.queue_revision, 1);
        loop {
            let state = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Stopped {
                break;
            }
            tokio::task::yield_now().await;
        }
        let recent = loop {
            let recent = client
                .call::<HistoryRecent>(&HistoryRecentParams {
                    limit: None,
                    before: None,
                })
                .await
                .unwrap();
            if recent.undelivered == 0 {
                break recent;
            }
            tokio::task::yield_now().await;
        };

        // The first entry did not play: it is marked with why, and no listen
        // names the file the scan read there. The other two played.
        let window = client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        let failed: Vec<Option<&str>> = window
            .entries
            .iter()
            .map(|entry| entry.failed_reason.as_deref())
            .collect();
        assert_eq!(failed, [Some("file_changed"), None, None]);
        let heard: Vec<Option<Id>> = recent
            .plays
            .iter()
            .map(|play| play.track.track_id.map(Into::into))
            .collect();
        assert_eq!(heard.len(), 2, "{heard:?}");
        assert!(
            !heard.contains(&Some(tracks[0].track_id.into())),
            "{heard:?}"
        );
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_volume_is_set_absolutely_kept_across_a_restart_and_refused_out_of_range() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let (first, client) = server(&scratch).await;
        assert_eq!(
            client.call::<PlaybackGet>(&PlaybackGetParams::default()).await.unwrap().volume,
            1.0
        );
        let set = PlaybackSetParams {
            player_id: None,
            command_id: key().into(),
            volume: Some(0.25),
            muted: None,
            shuffle: None,
            repeat: None,
        };
        client.call::<PlaybackSet>(&set).await.unwrap();
        // Sent again, it is answered from its receipt.
        client.call::<PlaybackSet>(&set).await.unwrap();
        client
            .call::<PlaybackSet>(&PlaybackSetParams {
                player_id: None,
                command_id: key().into(),
                volume: None,
                muted: Some(true),
                shuffle: None,
                repeat: None,
            })
            .await
            .unwrap();
        let state = client.call::<PlaybackGet>(&PlaybackGetParams::default()).await.unwrap();
        assert_eq!((state.volume, state.muted), (0.25, true));
        let refused = client
            .call::<PlaybackSet>(&PlaybackSetParams {
                player_id: None,
                command_id: key().into(),
                volume: Some(1.5),
                muted: None,
                shuffle: None,
                repeat: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(refused, ritornel_client::Error::Call(ref error) if error.data.code == ErrorCode::Invalid),
            "{refused:?}"
        );
        first.stop().await.unwrap();

        let (server, client) = server(&scratch).await;
        let state = client.call::<PlaybackGet>(&PlaybackGetParams::default()).await.unwrap();
        assert_eq!((state.volume, state.muted), (0.25, true));
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

/// What a call refused with: its code and its details.
fn refusal<T: std::fmt::Debug>(
    answer: Result<T, ritornel_client::Error>,
) -> (ErrorCode, serde_json::Value) {
    match answer {
        Err(ritornel_client::Error::Call(error)) => (
            error.data.code,
            serde_json::to_value(&error.data.details).unwrap(),
        ),
        other => panic!("expected an error from the server, and got {other:?}"),
    }
}

#[tokio::test]
async fn shuffle_repeat_queue_edits_and_stars_go_through_the_contract() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let (server, mut client) = server(&scratch).await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;

        // Play from here: the second row of a view of every song.
        let opened = client
            .call::<ListOpen>(&ListOpenParams {
                kind: ListKind::Songs,
                query: Query::default(),
                window: Some(Window {
                    offset: 0,
                    limit: 10,
                }),
                replaces: None,
            })
            .await
            .unwrap();
        let songs: Vec<SongRow> = opened
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Song(song) => Some(song.clone()),
                _ => None,
            })
            .collect();
        assert!(!songs.is_empty());
        let last = songs.len() - 1;
        let played = client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::View {
                    view: opened.view.clone(),
                },
                start: Some(u32::try_from(last).unwrap()),
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let in_order = client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        // The view's rows, in its order, from the row asked for.
        assert_eq!(played.entry_id, Some(in_order.entries[last].entry_id));
        let queued: Vec<_> = in_order
            .entries
            .iter()
            .map(|entry| entry.track.track_id)
            .collect();
        let listed: Vec<_> = songs.iter().map(|song| song.track_id).collect();
        assert_eq!(queued, listed);

        // The album's three tracks, paused, for the rest.
        let songs = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: folder.join("Tin Weather").to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        let played = client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: songs.iter().map(|song| song.track_id).collect(),
                },
                start: Some(1),
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        client
            .call::<PlaybackPause>(&PlaybackCommandParams {
                player_id: None,
                command_id: key().into(),
            })
            .await
            .unwrap();
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.queue_length, 3);

        // Shuffle on and repeat all, said back in the state.
        let set = client
            .call::<PlaybackSet>(&PlaybackSetParams {
                player_id: None,
                command_id: key().into(),
                volume: None,
                muted: None,
                shuffle: Some(true),
                repeat: Some(Repeat::All),
            })
            .await
            .unwrap();
        assert_eq!(set.queue_revision, played.queue_revision + 1);
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert!(state.shuffle);
        assert_eq!(state.repeat, Repeat::All);
        let window = |order| QueueWindowParams {
            player_id: None,
            offset: 0,
            limit: None,
            order: Some(order),
        };
        let play_order = client
            .call::<QueueWindow>(&window(QueueOrder::Play))
            .await
            .unwrap();
        assert_eq!(play_order.entries[0].entry_id, state.entry_id.unwrap());
        assert_eq!(play_order.current_index, Some(0));
        let up_next = client
            .call::<QueueWindow>(&window(QueueOrder::UpNext))
            .await
            .unwrap();
        assert_eq!(up_next.total, 2);
        assert_eq!(up_next.entries, play_order.entries[1..]);

        // An edit decided on an old revision is refused, and says the
        // revision there is.
        let stale = client
            .call::<QueueEdit>(&QueueEditParams::Add(QueueAddParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![songs[0].track_id],
                },
                place: QueuePlace::Next,
                context: None,
                expected_revision: Some(played.queue_revision),
                play_if_empty: None,
            }))
            .await;
        let (code, details) = refusal(stale);
        assert_eq!(code, ErrorCode::Conflict);
        assert_eq!(details["currentRevision"], set.queue_revision);
        // On the revision there is, it goes straight after the one on.
        let added = client
            .call::<QueueEdit>(&QueueEditParams::Add(QueueAddParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![songs[0].track_id],
                },
                place: QueuePlace::Next,
                context: None,
                expected_revision: Some(set.queue_revision),
                play_if_empty: None,
            }))
            .await
            .unwrap();
        assert_eq!(added.queue_revision, set.queue_revision + 1);
        let up_next = client
            .call::<QueueWindow>(&window(QueueOrder::UpNext))
            .await
            .unwrap();
        assert_eq!(up_next.total, 3);
        assert_eq!(up_next.entries[0].track.track_id, songs[0].track_id);
        let removed = client
            .call::<QueueEdit>(&QueueEditParams::Remove(QueueRemoveParams {
                player_id: None,
                command_id: key().into(),
                entry_ids: vec![up_next.entries[0].entry_id],
                expected_revision: None,
            }))
            .await
            .unwrap();
        assert_eq!(removed.queue_revision, added.queue_revision + 1);

        // Stars on the song on show in the state, and on its row.
        let recording = state.track.as_ref().unwrap().recording_id.unwrap();
        let rated = client
            .call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id: recording,
                rating: Some(80),
            })
            .await
            .unwrap();
        assert_eq!(rated.rating, Some(80));
        assert!(rated.receipt.library_revision.is_some());
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.track.as_ref().unwrap().rating, Some(80));
        let page = client
            .call::<AlbumsGet>(&AlbumGetParams {
                album: AlbumRef::Release {
                    id: state.track.as_ref().unwrap().release_id.unwrap(),
                },
            })
            .await
            .unwrap();
        let stars: Vec<Option<u32>> = page
            .tracks
            .iter()
            .filter(|track| track.recording_id == recording)
            .map(|track| track.rating)
            .collect();
        // Every appearance of the recording shows its stars.
        assert!(!stars.is_empty());
        assert!(stars.iter().all(|stars| *stars == Some(80)), "{stars:?}");
        let refused = client
            .call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id: recording,
                rating: Some(120),
            })
            .await;
        assert_eq!(refusal(refused).0, ErrorCode::Invalid);

        // Clearing stops the player and empties the queue.
        client
            .call::<QueueEdit>(&QueueEditParams::Clear(QueueClearParams {
                player_id: None,
                command_id: key().into(),
                expected_revision: None,
            }))
            .await
            .unwrap();
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(
            (state.status, state.queue_length),
            (PlaybackStatus::Stopped, 0)
        );
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_command_from_a_view_sent_again_after_the_view_ended_is_answered_from_its_receipt() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let (server, mut client) = server(&scratch).await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let opened = client
            .call::<ListOpen>(&ListOpenParams {
                kind: ListKind::Songs,
                query: Query::default(),
                window: None,
                replaces: None,
            })
            .await
            .unwrap();
        let view = || PlaySource::View {
            view: opened.view.clone(),
        };
        let play = PlaybackPlayParams {
            player_id: None,
            command_id: key().into(),
            source: view(),
            start: Some(0),
            context: None,
            shuffle: None,
        };
        let played = client.call::<PlaybackPlay>(&play).await.unwrap();
        let add = QueueAddParams {
            player_id: None,
            command_id: key().into(),
            source: view(),
            place: QueuePlace::End,
            context: None,
            expected_revision: None,
            play_if_empty: None,
        };
        let added = client
            .call::<QueueEdit>(&QueueEditParams::Add(add.clone()))
            .await
            .unwrap();
        client
            .call::<ListClose>(&ViewParams {
                view: opened.view.clone(),
            })
            .await
            .unwrap();
        // The view has ended: what was done with it is still answered.
        assert_eq!(client.call::<PlaybackPlay>(&play).await.unwrap(), played);
        assert_eq!(
            client
                .call::<QueueEdit>(&QueueEditParams::Add(add.clone()))
                .await
                .unwrap(),
            added
        );
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

async fn songs(client: &Client) -> Vec<SongRow> {
    let opened = client
        .call::<ListOpen>(&ListOpenParams {
            kind: ListKind::Songs,
            query: Query::default(),
            window: Some(Window {
                offset: 0,
                limit: 100,
            }),
            replaces: None,
        })
        .await
        .unwrap();
    opened
        .rows
        .into_iter()
        .filter_map(|row| match row {
            Row::Song(song) => Some(song),
            _ => None,
        })
        .collect()
}

/// At normal speed this track stays playing past the test deadline.
async fn scan_long_track(scratch: &Scratch, client: &mut Client) -> SongRow {
    let folder = scratch.0.join("music");
    std::fs::create_dir_all(&folder).unwrap();
    let seconds = u32::try_from(WAIT.as_secs()).unwrap() + 1;
    super::tone::write_aiff(&folder.join("tone.aiff"), "Tone", "1", 440.0, seconds);
    scanned(client, &folder.canonicalize().unwrap()).await;
    songs(client).await.remove(0)
}

async fn server_with_playback(scratch: &Scratch, playback: PlaybackRun) -> (Server, Client) {
    let run = Run {
        playback,
        ..Run::default()
    };
    let server = Server::start_run(
        HeldDir::take(scratch.0.join("data")).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        run,
    )
    .await
    .unwrap();
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(outgoing, incoming);
    client
        .hello(&HelloParams {
            presence: None,
            name: "playback-hung-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    (server, client)
}

#[tokio::test]
async fn stalled_audio_open_does_not_block_reads_or_library_writes_and_cancels_on_stop() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let hang = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(tokio::sync::Notify::new());
        let (hang_op, entered_op) = (Arc::clone(&hang), Arc::clone(&entered));
        let opener = OutputOpener::new(move |output, curve, cancel| {
            if hang_op.load(Ordering::SeqCst) {
                entered_op.notify_waiters();
                if cancel.wait_timeout(Duration::from_secs(30)).unwrap() {
                    return Err(RenderError::cancelled());
                }
                return Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "opening timed out",
                ));
            }
            AudioRenderer::open_with_curve(output, curve)
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let track = scan_long_track(&scratch, &mut client).await;
        let recording = track.recording_id;
        let appearance = track.track_id;

        // Open a second in-memory client so we can issue concurrent calls while
        // the first client's `playback.play` is stalled inside the audio opener.
        let (out2, in2) = server.connect_in_memory(TokenRole::Owner);
        let other = Client::over_memory(out2, in2);
        other
            .hello(&HelloParams {
                presence: None,
                name: "playback-hung-observer".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();

        let arrived = entered.notified();
        let play_task = tokio::spawn(async move {
            client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks {
                        track_ids: vec![appearance],
                    },
                    start: None,
                    context: None,
                    shuffle: None,
                })
                .await
                .unwrap();
            client
        });
        arrived.await;

        // While the audio device open is stalled for 30 s:
        // 1. playback.get returns immediately in Buffering state.
        let state = tokio::time::timeout(
            Duration::from_secs(2),
            other.call::<PlaybackGet>(&PlaybackGetParams::default()),
        )
        .await
        .expect("playback.get must not block on stalled open")
        .unwrap();
        assert_eq!(state.status, PlaybackStatus::Buffering);

        // 2. A library write (library.setRating) commits immediately unblocked.
        let rated = tokio::time::timeout(
            Duration::from_secs(2),
            other.call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id: recording,
                rating: Some(90),
            }),
        )
        .await
        .expect("ratings.set must not block on stalled open")
        .unwrap();
        assert_eq!(rated.rating, Some(90));

        // 3. playback.stop cancels the stalled open immediately instead of waiting 30 s.
        tokio::time::timeout(
            Duration::from_secs(2),
            other.call::<PlaybackStop>(&PlaybackCommandParams {
                player_id: None,
                command_id: key().into(),
            }),
        )
        .await
        .expect("playback.stop must cancel a stalled open immediately")
        .unwrap();
        let client = play_task.await.unwrap();
        let stopped = other
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(stopped.status, PlaybackStatus::Stopped);

        // 4. Once the audio output is healthy again, playback opens and plays.
        hang.store(false, Ordering::SeqCst);
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![appearance],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let playing = other
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(playing.status, PlaybackStatus::Playing);
        assert_eq!(playing.track.as_ref().unwrap().rating, Some(90));
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn open_timeout_reports_unreachable_and_recovers_on_resume() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let hang = Arc::new(AtomicBool::new(true));
        let hang_op = Arc::clone(&hang);
        let opener = OutputOpener::new(move |output, curve, cancel| {
            if hang_op.load(Ordering::SeqCst) {
                if cancel.wait_timeout(Duration::from_millis(80)).unwrap() {
                    return Err(RenderError::cancelled());
                }
                return Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "opening the audio output timed out",
                ));
            }
            AudioRenderer::open_with_curve(output, curve)
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let track = scan_long_track(&scratch, &mut client).await;

        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![track.track_id],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let failed = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(failed.status, PlaybackStatus::Paused);
        assert_eq!(
            failed.output.problem.as_ref().and_then(|p| p.reason),
            Some(OutputProblemReason::Unreachable)
        );

        // Once the device comes back, playback.resume clears the fault and plays.
        hang.store(false, Ordering::SeqCst);
        client
            .call::<PlaybackResume>(&PlaybackCommandParams {
                player_id: None,
                command_id: key().into(),
            })
            .await
            .unwrap();
        let resumed = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(resumed.status, PlaybackStatus::Playing);
        assert!(resumed.output.problem.is_none());
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn server_stop_cancels_stalled_audio_open_immediately() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_op = Arc::clone(&entered);
        let opener = OutputOpener::new(move |_, _, cancel| {
            entered_op.notify_waiters();
            if cancel.wait_timeout(Duration::from_secs(30)).unwrap() {
                return Err(RenderError::cancelled());
            }
            Err(RenderError::output(
                OutputProblemReason::Unreachable,
                None,
                "opening timed out",
            ))
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 100 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let tracks = songs(&client).await;

        let arrived = entered.notified();
        let _play_task = tokio::spawn(async move {
            let _ = client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks {
                        track_ids: vec![tracks[0].track_id],
                    },
                    start: None,
                    context: None,
                    shuffle: None,
                })
                .await;
        });
        arrived.await;

        tokio::time::timeout(Duration::from_secs(3), server.stop())
            .await
            .expect("server.stop must cancel stalled audio open immediately")
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn replayed_stop_does_not_cancel_newer_stalled_audio_open() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (entered_op, gate_op, cancelled_op) = (
            Arc::clone(&entered),
            Arc::clone(&gate),
            Arc::clone(&cancelled),
        );
        let opener = OutputOpener::new(move |output, curve, scope| {
            entered_op.notify_waiters();
            let (lock, cv) = &*gate_op;
            let mut released = lock.lock().unwrap();
            while !*released {
                if scope.is_cancelled() {
                    cancelled_op.store(true, Ordering::SeqCst);
                    return Err(RenderError::cancelled());
                }
                released = cv
                    .wait_timeout(released, Duration::from_millis(10))
                    .unwrap()
                    .0;
            }
            if scope.is_cancelled() {
                cancelled_op.store(true, Ordering::SeqCst);
                return Err(RenderError::cancelled());
            }
            AudioRenderer::open_with_curve(output, curve)
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let track = scan_long_track(&scratch, &mut client).await;

        let (out2, in2) = server.connect_in_memory(TokenRole::Owner);
        let other = Client::over_memory(out2, in2);
        other
            .hello(&HelloParams {
                presence: None,
                name: "replay-observer".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();

        // Execute and record a stop command with key `stop_key`.
        let stop_key = key();
        let first_stop = other
            .call::<PlaybackStop>(&PlaybackCommandParams {
                player_id: None,
                command_id: stop_key.into(),
            })
            .await
            .unwrap();

        // Start playback whose audio open waits on `gate`.
        let arrived = entered.notified();
        let appearance = track.track_id;
        let play_task = tokio::spawn(async move {
            client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks {
                        track_ids: vec![appearance],
                    },
                    start: None,
                    context: None,
                    shuffle: None,
                })
                .await
                .unwrap();
        });
        arrived.await;

        // Replaying the earlier stop command must return the stored receipt
        // without cancelling the newer in-flight open.
        let replayed = tokio::time::timeout(
            Duration::from_secs(2),
            other.call::<PlaybackStop>(&PlaybackCommandParams {
                player_id: None,
                command_id: stop_key.into(),
            }),
        )
        .await
        .expect("replayed stop must return immediately")
        .unwrap();
        assert_eq!(replayed.receipt.command_id, first_stop.receipt.command_id);

        let during = other
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(during.status, PlaybackStatus::Buffering);

        // Release the gate and confirm the open succeeded uncancelled.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        play_task.await.unwrap();
        assert!(!cancelled.load(Ordering::SeqCst));
        let playing = other
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(playing.status, PlaybackStatus::Playing);
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn skip_and_queue_remove_during_slow_open_leave_playback_playing() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let fail_first = Arc::new(AtomicBool::new(true));
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (fail_op, entered_op, gate_op, cancelled_op) = (
            Arc::clone(&fail_first),
            Arc::clone(&entered),
            Arc::clone(&gate),
            Arc::clone(&cancelled),
        );
        let opener = OutputOpener::new(move |output, curve, scope| {
            if fail_op.swap(false, Ordering::SeqCst) {
                return Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "output unavailable on initial load",
                ));
            }
            entered_op.notify_waiters();
            let (lock, cv) = &*gate_op;
            let mut released = lock.lock().unwrap();
            while !*released {
                if scope.is_cancelled() {
                    cancelled_op.store(true, Ordering::SeqCst);
                    return Err(RenderError::cancelled());
                }
                released = cv
                    .wait_timeout(released, Duration::from_millis(10))
                    .unwrap()
                    .0;
            }
            if scope.is_cancelled() {
                cancelled_op.store(true, Ordering::SeqCst);
                return Err(RenderError::cancelled());
            }
            AudioRenderer::open_with_curve(output, curve)
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let tracks = songs(&client).await;
        let track = tracks[0].track_id;

        // Seed three entries via playback.play while the first open fails,
        // leaving the player paused with an unopened output and known entry IDs.
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![track, track, track],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let window = client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                order: Some(QueueOrder::Queue),
                offset: 0,
                limit: Some(10),
            })
            .await
            .unwrap();
        let entry0 = window.entries[0].entry_id;
        let entry1 = window.entries[1].entry_id;
        let entry2 = window.entries[2].entry_id;

        let make_client = async |name: &str| {
            let (out, inc) = server.connect_in_memory(TokenRole::Owner);
            let c = Client::over_memory(out, inc);
            c.hello(&HelloParams {
                presence: None,
                name: name.to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
            c
        };
        let remover = make_client("remover").await;
        let skipper = make_client("skipper").await;
        let observer = make_client("observer").await;

        let arrived = entered.notified();
        let resume_task = tokio::spawn(async move {
            client
                .call::<PlaybackResume>(&PlaybackCommandParams {
                    player_id: None,
                    command_id: key().into(),
                })
                .await
                .unwrap();
        });
        arrived.await;

        // Enqueue both an unrelated queue.remove and a skip while the first
        // open is in flight; neither may cancel the open into a paused state.
        let remove_task = tokio::spawn(async move {
            remover
                .call::<QueueEdit>(&QueueEditParams::Remove(QueueRemoveParams {
                    player_id: None,
                    command_id: key().into(),
                    entry_ids: vec![entry2],
                    expected_revision: None,
                }))
                .await
                .unwrap();
        });
        let skip_task = tokio::spawn(async move {
            skipper
                .call::<PlaybackSkip>(&PlaybackSkipParams {
                    player_id: None,
                    command_id: key().into(),
                    from_entry_id: entry0,
                    direction: SkipDirection::Next,
                })
                .await
                .unwrap();
            skipper
        });
        // Confirm the open is still active (Buffering) and uncancelled while
        // remove and skip are queued against the server.
        let during = observer
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(during.status, PlaybackStatus::Buffering);
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        resume_task.await.unwrap();
        remove_task.await.unwrap();
        let skipper = skip_task.await.unwrap();

        assert!(!cancelled.load(Ordering::SeqCst));
        let state = skipper
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.status, PlaybackStatus::Playing);
        assert_eq!(state.entry_id, Some(entry1));
        assert_eq!(state.queue_length, 2);
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_active_server_without_stop_releases_data_dir_and_recovers() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let (server, mut client) = server_at(&scratch, 1).await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let tracks = songs(&client).await;

        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![tracks[0].track_id],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let playing = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(playing.status, PlaybackStatus::Playing);

        // Drop without calling `server.stop()`; the actor task must exit and
        // release the data directory immediately so a fresh run can start.
        drop(client);
        drop(server);

        let (restarted, client2) = server_at(&scratch, 1).await;
        let restored = client2
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(restored.status, PlaybackStatus::Paused);
        restarted.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_queue_clear_during_stalled_open_returns_conflict_without_cancelling() {
    tokio::time::timeout(WAIT, async {
        let scratch = scratch();
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (entered_op, gate_op, cancelled_op) = (
            Arc::clone(&entered),
            Arc::clone(&gate),
            Arc::clone(&cancelled),
        );
        let opener = OutputOpener::new(move |output, curve, scope| {
            entered_op.notify_waiters();
            let (lock, cv) = &*gate_op;
            let mut released = lock.lock().unwrap();
            while !*released {
                if scope.is_cancelled() {
                    cancelled_op.store(true, Ordering::SeqCst);
                    return Err(RenderError::cancelled());
                }
                released = cv
                    .wait_timeout(released, Duration::from_millis(10))
                    .unwrap()
                    .0;
            }
            if scope.is_cancelled() {
                cancelled_op.store(true, Ordering::SeqCst);
                return Err(RenderError::cancelled());
            }
            AudioRenderer::open_with_curve(output, curve)
        });
        let (server, mut client) = server_with_playback(
            &scratch,
            PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                opener: Some(opener),
                ..PlaybackRun::default()
            },
        )
        .await;
        let folder = album(&scratch);
        scanned(&mut client, &folder).await;
        let tracks = songs(&client).await;
        let track = tracks[0].track_id;

        let (out, inc) = server.connect_in_memory(TokenRole::Owner);
        let other = Client::over_memory(out, inc);
        other
            .hello(&HelloParams {
                presence: None,
                name: "other".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();

        let arrived = entered.notified();
        let play_task = tokio::spawn(async move {
            client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks {
                        track_ids: vec![track],
                    },
                    start: None,
                    context: None,
                    shuffle: None,
                })
                .await
                .unwrap();
        });
        arrived.await;

        // A stale expected_revision must fail fast with Conflict without
        // cancelling the in-flight audio open.
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            other.call::<QueueEdit>(&QueueEditParams::Clear(QueueClearParams {
                player_id: None,
                command_id: key().into(),
                expected_revision: Some(999_999),
            })),
        )
        .await
        .expect("stale queue.clear must fail immediately")
        .expect_err("stale queue.clear must return Conflict");
        assert!(
            matches!(
                err,
                ritornel_client::Error::Call(ref e) if e.data.code == ErrorCode::Conflict
            ),
            "expected Conflict, got {err:?}"
        );
        assert!(!cancelled.load(Ordering::SeqCst));

        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        play_task.await.unwrap();
        assert!(!cancelled.load(Ordering::SeqCst));
        let playing = other
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(playing.status, PlaybackStatus::Playing);
        server.stop().await.unwrap();
    })
    .await
    .unwrap();
}
