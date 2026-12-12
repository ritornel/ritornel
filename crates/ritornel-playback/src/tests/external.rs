//! An external player beside the server's own, in one `server.db`: what is
//! written of each, and that neither touches the other's; a move between
//! them; and what is done at the device itself. The fake stands for a device
//! that fetches each file.

use ritornel_contract::{
    HandoffResult, HardwareKind, LinkHandoffParams, OutputMode, OutputProblemReason,
    PlaybackMoveParams, PlayedVia,
};
use ritornel_domain::history::{CopyKind, EndReason};

use super::*;
use crate::{AddTracks, Place, PlayerEvent, TrackMeta};

/// What the external player's queue, session and listens are kept by.
const KITCHEN: Id = Id::from_bytes([0xe5; 16]);

/// An external player of a [`Rig`]'s server.
struct Device {
    player: Player,
    fake: Fake,
}

impl Device {
    /// As the last run left it, on a fake of its own.
    fn restore(rig: &Rig) -> Self {
        let fake = Fake::default();
        fake.direct();
        fake.clocked(rig.keeper.clone());
        for track in &ALBUM {
            fake.track(
                format!("{ROOT}/{}", track.file),
                u64::try_from(track.length_ms).unwrap(),
            );
        }
        let setup = PlayerSetup {
            player_id: KITCHEN,
            device: Some((HardwareKind::Speaker.into(), PlayedVia::Upnp.into())),
            platform: None,
            ..setup(
                &rig.identity,
                rig.run,
                &rig.clock,
                &rig.keeper,
                &rig.entropy,
            )
        };
        let (player, _) =
            Player::restore(setup, fake.renderer(), &rig.server, Some(&rig.library)).unwrap();
        Self { player, fake }
    }

    fn tick(&mut self, rig: &Rig) -> Vec<PlayerEvent> {
        self.player.tick(&rig.server, Some(&rig.library)).unwrap()
    }

    fn play(&mut self, rig: &mut Rig, start: usize) {
        let request = rig.request("playback.play");
        let what = PlayTracks {
            tracks: rig.tracks.clone(),
            start: Some(start),
            context: (ContextKind::Album, None),
            actor: None,
            shuffle: None,
            known: false,
        };
        self.player
            .play(request, what, &rig.server, Some(&rig.library))
            .unwrap();
        self.tick(rig);
    }

    /// Lets `ms` pass here and at the server's own player.
    fn pass(&mut self, rig: &mut Rig, ms: i64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(1000);
            self.fake.advance(u64::try_from(step).unwrap());
            rig.pass(step);
            self.tick(rig);
            left -= step;
        }
    }

    fn pause(&mut self, rig: &mut Rig) {
        let request = rig.request("playback.pause");
        self.player.pause(request, &rig.server).unwrap();
    }

    fn resume(&mut self, rig: &mut Rig) {
        let request = rig.request("playback.resume");
        self.player
            .resume(request, &rig.server, Some(&rig.library))
            .unwrap();
        self.tick(rig);
    }

    fn handoff(&mut self, rig: &Rig, params: LinkHandoffParams) -> HandoffResult {
        self.player
            .handoff(params, &rig.server, &mut Vec::new())
            .unwrap()
    }
}

/// How many rows of each of the player's tables are the external player's.
fn kept(rig: &Rig) -> (i64, i64, i64) {
    rig.server
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT (SELECT count(*) FROM playback_session WHERE player_uuid = ?1),
                        (SELECT count(*) FROM queue_entry WHERE player_uuid = ?1),
                        (SELECT count(*) FROM observation_outbox WHERE player_uuid = ?1)",
                [KITCHEN.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap()
}

/// The staged listens of each player, oldest first.
fn listens(rig: &Rig) -> (Vec<Staged>, Vec<Staged>) {
    rig.staged()
        .into_iter()
        .partition(|listen| listen.started.player != KITCHEN)
}

#[test]
fn an_external_player_is_written_with_its_first_change_and_not_when_it_is_found() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.tick(&rig);
    rig.wait(60_000);
    device.tick(&rig);
    assert_eq!(kept(&rig), (0, 0, 0));
    let state = device.player.state();
    assert_eq!(
        (state.status, state.queue_length, state.output_mode),
        (Status::Stopped, 0, OutputMode::Direct)
    );
    // Its volume is the device's own: none is set on it.
    assert_eq!(device.fake.volume(), None);
    assert_eq!(rig.fake.volume(), Some(1.0));
    // What the device says of its volume is shown, and is not a change.
    device.fake.remote(super::super::Event::RemoteVolume {
        volume: 0.5,
        muted: true,
    });
    device.tick(&rig);
    let state = device.player.state();
    assert_eq!((state.volume, state.muted), (0.5, true));
    assert_eq!(kept(&rig), (0, 0, 0));
    drop(device);
    let mut device = Device::restore(&rig);
    assert_eq!(kept(&rig), (0, 0, 0));

    // Queued on and not played, it has a session that says who it plays for.
    let request = rig.request("queue.add");
    let what = AddTracks {
        known: false,
        tracks: rig.tracks.clone(),
        place: Place::End,
        context: (ContextKind::Manual, None),
        actor: None,
        play_if_empty: false,
    };
    device
        .player
        .add(request, None, what, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(kept(&rig), (1, 4, 0));
    let listener = History::new(&rig.library).default_listener().unwrap();
    assert!(listener.is_some());
    assert_eq!(
        crate::store::playback_listener(&rig.server, KITCHEN).unwrap(),
        listener
    );
    // The server's own has what it had.
    let own = rig.identity.server_id;
    assert!(crate::store::queue(&rig.server, own).unwrap().is_empty());
    assert_eq!(
        crate::store::playback_session(&rig.server, own)
            .unwrap()
            .queue_revision,
        0
    );
}

#[test]
fn two_players_of_one_server_keep_their_own_queues_listens_and_places() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    let own = rig.identity.server_id;
    rig.play(0);
    device.play(&mut rig, 1);
    device.pass(&mut rig, 30_000);
    // Both are heard at once, and each listen says whose it is and what it
    // was rendered on.
    let ([here], [there]) = (
        <[Staged; 1]>::try_from(listens(&rig).0).unwrap(),
        <[Staged; 1]>::try_from(listens(&rig).1).unwrap(),
    );
    assert_eq!((here.ended, there.ended.clone()), (None, None));
    assert_eq!(
        (
            here.started.player,
            (here.started.hardware_kind, here.started.via),
            here.started.platform,
            here.started.output_name.as_deref(),
            here.started.copy_kind
        ),
        (
            own,
            (None, None),
            Some(crate::current_platform()),
            Some("fake"),
            CopyKind::Master
        )
    );
    assert_eq!(
        (
            there.started.player,
            there.started.played_on_server,
            (there.started.hardware_kind, there.started.via),
            there.started.platform,
            there.started.output_name.as_deref(),
            there.started.copy_kind,
        ),
        (
            KITCHEN,
            own,
            (
                Some(HardwareKind::Speaker.into()),
                Some(PlayedVia::Upnp.into())
            ),
            None,
            Some("fake"),
            CopyKind::StreamMaster,
        )
    );
    // An edit of one queue leaves the other, whose rows are none of its.
    let here_rows = crate::store::queue(&rig.server, own).unwrap();
    let there_rows = crate::store::queue(&rig.server, KITCHEN).unwrap();
    assert_eq!((here_rows.len(), there_rows.len()), (4, 4));
    assert!(
        here_rows
            .iter()
            .all(|entry| there_rows.iter().all(|other| other.row != entry.row))
    );
    rig.set(Some(true), Some(super::super::Repeat::All));
    assert_eq!(
        crate::store::queue(&rig.server, KITCHEN).unwrap(),
        there_rows
    );
    let revisions = |rig: &Rig| {
        [own, KITCHEN].map(|player| {
            let session = crate::store::playback_session(&rig.server, player).unwrap();
            (session.queue_revision, session.shuffle)
        })
    };
    assert_eq!(revisions(&rig), [(2, true), (1, false)]);
    let request = rig.request("playback.play");
    let what = PlayTracks {
        tracks: rig.tracks[2..].to_vec(),
        start: None,
        context: (ContextKind::Manual, None),
        actor: None,
        shuffle: None,
        known: false,
    };
    device
        .player
        .play(request, what, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(crate::store::queue(&rig.server, KITCHEN).unwrap().len(), 2);
    assert_eq!(crate::store::queue(&rig.server, own).unwrap().len(), 4);
    assert_eq!(revisions(&rig), [(2, true), (2, false)]);
    device.pass(&mut rig, 10_000);

    // The run dies with both playing. The next closes both where they were,
    // before either player is there, and each is its own player's to resume.
    let open = listens(&rig);
    let (here, there) = (
        open.0.last().unwrap().started.listen_id,
        open.1.last().unwrap().started.listen_id,
    );
    let mut closed = crate::store::close_crashed_listens(&rig.server).unwrap();
    closed.sort_unstable();
    let mut expected = vec![here, there];
    expected.sort_unstable();
    assert_eq!(closed, expected);
    for (player, listen) in [(own, here), (KITCHEN, there)] {
        let staged = crate::store::staged_listen(&rig.server, listen)
            .unwrap()
            .unwrap();
        assert_eq!(staged.started.player, player);
        let ended = staged.ended.unwrap();
        assert_eq!(
            (ended.end_reason, ended.end_position_ms),
            (EndReason::Crash, staged.checkpoint_position_ms)
        );
        let session = crate::store::playback_session(&rig.server, player).unwrap();
        assert_eq!(session.resume_listen, Some(listen));
    }
    assert!(rig.restart(0xb1).is_empty());
    let mut device = Device::restore(&rig);
    rig.resume();
    device.resume(&mut rig);
    device.pass(&mut rig, 6_000);
    let (here_now, there_now) = listens(&rig);
    assert_eq!(here_now.last().unwrap().started.continues, Some(here));
    assert_eq!(there_now.last().unwrap().started.continues, Some(there));

    // A device found again while the server's own player plays closes its
    // own listen, and not the one being heard.
    let heard = rig.player.open_listen().unwrap();
    let device = Device::restore(&rig);
    assert_eq!(device.player.status(), Status::Paused);
    assert!(
        crate::store::staged_listen(&rig.server, heard)
            .unwrap()
            .unwrap()
            .ended
            .is_none()
    );
    let mut still_open = rig.staged();
    still_open.retain(|listen| listen.ended.is_none());
    assert_eq!(still_open.len(), 1);

    // Each is taken in at its own endpoint.
    History::new(&rig.library)
        .ensure_external_player(own, KITCHEN, "Kitchen")
        .unwrap();
    rig.player.shutdown(&rig.server).unwrap();
    let delivered = rig.deliver();
    assert_eq!(
        (delivered.failed.len(), delivered.quarantined.len()),
        (0, 0)
    );
    let heard: Vec<String> = rig
        .library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT DISTINCT e.name || ' ' || json_extract(o.record, '$.copyKind') || ' '
                        || coalesce(json_extract(o.record, '$.hardwareKind'), '-') || ' '
                        || coalesce(json_extract(o.record, '$.via'), '-')
                 FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 JOIN server s ON s.id = e.server_id
                 WHERE o.kind = 'capture'
                   AND json_extract(o.record, '$.playedOnServerId')
                       = 'server_' || lower(hex(s.public_uuid))
                 ORDER BY 1",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(
        heard,
        [
            "Kitchen stream_master speaker upnp".to_owned(),
            "player master - -".to_owned(),
        ]
    );
    assert!(rig.staged().is_empty());
}

#[test]
fn a_move_between_two_players_of_one_server_carries_the_queue_and_the_listen_on() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    let own = rig.identity.server_id;
    rig.play(0);
    rig.pass(60_000);
    let left = rig.player.open_listen().unwrap();
    let entry = rig.entry();
    let queue = rig.queue();
    let movement = PlaybackMoveParams {
        command_id: id(0xd0).into(),
        from_player_id: own.into(),
        to_player_id: KITCHEN.into(),
        entry_id: entry.into(),
    };
    let take = LinkHandoffParams::Take { movement };
    let taken = rig
        .player
        .handoff(take.clone(), &rig.server, &mut Vec::new())
        .unwrap();
    let HandoffResult::Taken { snapshot } = taken.clone() else {
        panic!("{taken:?}")
    };
    let load = LinkHandoffParams::Load {
        movement,
        handoff_id: id(0xb4).into(),
        snapshot: Some(snapshot),
    };
    assert_eq!(device.handoff(&rig, load.clone()), HandoffResult::Loaded);
    device.tick(&rig);
    device.pass(&mut rig, 20_000);
    // Until the source is let go, an entry is in both queues, as one entry.
    assert_eq!(rig.queue(), queue);
    assert_eq!(
        crate::store::queue(&rig.server, KITCHEN)
            .unwrap()
            .iter()
            .map(|entry| entry.entry_id)
            .collect::<Vec<_>>(),
        queue.iter().map(|entry| entry.0).collect::<Vec<_>>()
    );
    // What is done at the destination leaves the source's take as it was.
    device.pause(&mut rig);
    device.resume(&mut rig);
    assert_eq!(
        rig.player
            .handoff(take, &rig.server, &mut Vec::new())
            .unwrap(),
        taken
    );
    rig.player
        .handoff(
            LinkHandoffParams::Release { movement },
            &rig.server,
            &mut Vec::new(),
        )
        .unwrap();
    assert!(rig.queue().is_empty());
    assert_eq!(crate::store::queue(&rig.server, KITCHEN).unwrap().len(), 4);
    assert_eq!(device.handoff(&rig, load), HandoffResult::Loaded);
    let onward = device.player.open_listen().unwrap();
    let staged = crate::store::staged_listen(&rig.server, onward)
        .unwrap()
        .unwrap();
    assert_eq!(staged.started.continues, Some(left));
    assert_eq!(staged.started.entry, Some(entry));

    // And back, to the player it came from.
    let back = PlaybackMoveParams {
        command_id: id(0xd1).into(),
        from_player_id: KITCHEN.into(),
        to_player_id: own.into(),
        entry_id: entry.into(),
    };
    let HandoffResult::Taken { snapshot } =
        device.handoff(&rig, LinkHandoffParams::Take { movement: back })
    else {
        panic!("not taken")
    };
    rig.player
        .handoff(
            LinkHandoffParams::Load {
                movement: back,
                handoff_id: id(0xb5).into(),
                snapshot: Some(snapshot),
            },
            &rig.server,
            &mut Vec::new(),
        )
        .unwrap();
    rig.tick();
    device.handoff(&rig, LinkHandoffParams::Release { movement: back });
    device.pass(&mut rig, 60_000);
    assert!(
        crate::store::queue(&rig.server, KITCHEN)
            .unwrap()
            .is_empty()
    );
    rig.skip(Direction::Next);
    rig.pause();
    rig.deliver();
    // Three listens at two endpoints are one play.
    let [play] = <[PlayRow; 1]>::try_from(
        rig.plays()
            .into_iter()
            .filter(|play| play.title.as_deref() == Some("Paper Kites"))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert_eq!((play.listens.len(), play.played_ms), (3, Some(140_000)));
    let endpoints: i64 = rig
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(DISTINCT endpoint_id) FROM history_observation
                 WHERE kind = 'capture'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(endpoints, 2);
}

#[test]
fn what_is_done_at_the_device_is_followed_and_is_no_fault() {
    use super::super::Event;
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.play(&mut rig, 0);
    device.pass(&mut rig, 10_000);
    let listen = device.player.open_listen().unwrap();

    device.fake.remote(Event::RemotePaused);
    let events = device.tick(&rig);
    assert!(events.contains(&PlayerEvent::State));
    assert_eq!(device.player.status(), Status::Paused);
    let state = device.player.state();
    assert_eq!((state.position_ms, state.output_failing), (10_000, None));
    // Said again, or while paused here, it changes nothing.
    device.fake.remote(Event::RemotePaused);
    assert!(!device.tick(&rig).contains(&PlayerEvent::State));
    device.pass(&mut rig, 5_000);
    let staged = crate::store::staged_listen(&rig.server, listen)
        .unwrap()
        .unwrap();
    assert_eq!((staged.heard.pause_count, staged.ended), (1, None));

    device.fake.remote(Event::RemoteResumed);
    let events = device.tick(&rig);
    assert_eq!(device.player.status(), Status::Playing);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, PlayerEvent::Began { .. })),
        "{events:?}"
    );
    device.fake.remote(Event::RemoteResumed);
    assert!(!device.tick(&rig).contains(&PlayerEvent::State));
    device.pass(&mut rig, 10_000);
    assert_eq!(device.player.open_listen(), Some(listen));
    assert_eq!(device.player.state().position_ms, 20_000);

    // Paused there just as it is paused here, it is paused once.
    device.fake.remote(Event::RemotePaused);
    device.pause(&mut rig);
    assert_eq!(device.player.status(), Status::Paused);
    let staged = crate::store::staged_listen(&rig.server, listen)
        .unwrap()
        .unwrap();
    assert_eq!(staged.heard.pause_count, 2);
    device.resume(&mut rig);

    // The volume, out of its range and not a number included.
    for (said, shown) in [(0.25, 0.25), (3.0, 1.0), (-1.0, 0.0), (f32::NAN, 0.0)] {
        device.fake.remote(Event::RemoteVolume {
            volume: said,
            muted: false,
        });
        device.tick(&rig);
        assert_eq!(device.player.state().volume, shown, "{said}");
    }
    assert_eq!(device.fake.volume(), None);
    // Set here, it is the device's to carry out.
    let request = rig.request("playback.set");
    device
        .player
        .set_volume(request, Some(0.5), None, &rig.server)
        .unwrap();
    assert_eq!(device.fake.output_volume(), Some((0.5, false)));
    // Muted, the device keeps its volume.
    let request = rig.request("playback.set");
    device
        .player
        .set_volume(request, None, Some(true), &rig.server)
        .unwrap();
    assert_eq!(device.fake.output_volume(), Some((0.5, true)));

    // Set just as it is turned at the device, what is left out is as the
    // device has it now.
    for (volume, muted, expected) in [
        (None, Some(false), (0.25, false)),
        (Some(0.75), None, (0.75, true)),
    ] {
        device.fake.remote(Event::RemoteVolume {
            volume: 0.25,
            muted: true,
        });
        let request = rig.request("playback.set");
        device
            .player
            .set_volume(request, volume, muted, &rig.server)
            .unwrap();
        let state = device.player.state();
        assert_eq!((state.volume, state.muted), expected);
        assert_eq!(
            device.fake.output_volume(),
            Some((expected.0 as f32, expected.1))
        );
        let saved = crate::store::playback_session(&rig.server, KITCHEN).unwrap();
        assert_eq!((saved.volume, saved.muted), expected);
    }

    // With nothing on the device, its buttons do nothing here.
    let request = rig.request("playback.stop");
    device.player.stop(request, &rig.server).unwrap();
    for event in [Event::RemoteResumed, Event::RemotePaused] {
        device.fake.remote(event);
        device.tick(&rig);
        assert_eq!(device.player.status(), Status::Stopped);
    }
}

#[test]
fn device_advance_preserves_the_error_count() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.fake.gapless();
    device.fake.broken(file(0), "missing");
    device.fake.cut(file(2), 0);
    // One failed open, a device advance and two failures, then a good track.
    rig.tracks.insert(2, rig.tracks[2]);
    device.play(&mut rig, 0);
    device.pass(&mut rig, 1_000);
    assert_eq!(device.fake.queued(), Some(file(2)));
    device.fake.skip_to_next();
    device.tick(&rig);
    assert_eq!(device.player.status(), Status::Playing);
    device.pass(&mut rig, 10);
    assert_eq!(device.player.status(), Status::Playing);
    device.pass(&mut rig, 10);
    let state = device.player.state();
    assert_eq!(state.status, Status::Stopped);
    assert_eq!(state.current.unwrap().index, 3);
    let [listen] = listens(&rig).1.try_into().unwrap();
    assert_eq!(listen.ended.unwrap().end_reason, EndReason::Next);
}

#[test]
fn remote_seeks_move_the_playhead_and_preserve_only_the_heard_ranges() {
    use crate::Event;
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.play(&mut rig, 0);
    device.pass(&mut rig, 5000);
    let listen = device.player.open_listen().unwrap();
    for (position_ms, interval) in [(50000, 2000), (1000, 3000)] {
        let progress = device.fake.renderer().progress();
        device.fake.remote(Event::RemoteSeek {
            span: progress.span,
            played: progress.played,
            position_ms,
        });
        device.tick(&rig);
        assert_eq!(device.player.state().position_ms, position_ms as i64);
        device.pass(&mut rig, interval);
        assert_eq!(
            device.player.state().position_ms,
            position_ms as i64 + interval
        );
    }
    let request = rig.request("playback.stop");
    device.player.stop(request, &rig.server).unwrap();
    let heard = crate::store::staged_listen(&rig.server, listen)
        .unwrap()
        .unwrap()
        .heard;
    assert_eq!((heard.played_ms, heard.seek_count), (10000, 2));
    assert_eq!(device.player.state().seeks, 2);
    assert_eq!(heard.ranges_json, "[[0,5000],[50000,52000]]");
}

#[test]
fn a_device_played_on_after_its_queue_was_taken_keeps_its_queue() {
    use super::super::Event;
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.play(&mut rig, 0);
    device.pass(&mut rig, 10_000);
    let movement = PlaybackMoveParams {
        command_id: id(0xd0).into(),
        from_player_id: KITCHEN.into(),
        to_player_id: rig.identity.server_id.into(),
        entry_id: device.player.state().current.unwrap().entry_id.into(),
    };
    device.handoff(&rig, LinkHandoffParams::Take { movement });
    assert_eq!(device.player.status(), Status::Paused);
    // Played on, and paused where it is again: it is not what was taken.
    device.fake.remote(Event::RemoteResumed);
    device.fake.remote(Event::RemotePaused);
    device.tick(&rig);
    assert_eq!(device.player.status(), Status::Paused);
    device.handoff(&rig, LinkHandoffParams::Release { movement });
    assert_eq!(device.player.state().queue_length, 4);
    assert!(device.player.open_listen().is_some());
}

/// The first drain of a release finds the source as it was taken, and the
/// next, the last before its track is let go, finds it played on.
#[test]
fn a_device_played_on_as_its_release_arrives_is_left_playing() {
    use super::super::Event;
    let mut rig = Rig::new();
    for (drains, played_on) in [(0, true), (1, true), (9, false)] {
        let mut device = Device::restore(&rig);
        device.play(&mut rig, 0);
        device.pass(&mut rig, 10_000);
        let listen = device.player.open_listen().unwrap();
        let movement = PlaybackMoveParams {
            command_id: (id(0xc0 + u8::try_from(drains).unwrap())).into(),
            from_player_id: KITCHEN.into(),
            to_player_id: rig.identity.server_id.into(),
            entry_id: device.player.state().current.unwrap().entry_id.into(),
        };
        device.handoff(&rig, LinkHandoffParams::Take { movement });
        device.fake.remote_after(drains, Event::RemoteResumed);
        let release = LinkHandoffParams::Release { movement };
        assert_eq!(
            device.handoff(&rig, release.clone()),
            HandoffResult::Released
        );
        let state = device.player.state();
        if played_on {
            assert_eq!((state.status, state.queue_length), (Status::Playing, 4));
            assert_eq!(device.player.open_listen(), Some(listen));
            // Nor does the release, sent again.
            device.handoff(&rig, release);
            device.pass(&mut rig, 5_000);
            assert_eq!(device.player.state().position_ms, 15_000);
        } else {
            assert_eq!((state.status, state.queue_length), (Status::Stopped, 0));
            assert_eq!(device.player.open_listen(), None);
        }
        device.player.shutdown(&rig.server).unwrap();
    }
}

#[test]
fn why_a_device_cannot_be_played_through_is_said_until_it_can() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.play(&mut rig, 0);
    device.pass(&mut rig, 10_000);
    let listen = device.player.open_listen().unwrap();
    device.fake.take_over("Evening Radio");
    device.tick(&rig);
    let failing = device.player.state().output_failing.unwrap();
    assert_eq!(
        (failing.reason, failing.source.as_deref()),
        (Some(OutputProblemReason::TakenOver), Some("Evening Radio"))
    );
    assert_eq!(device.player.status(), Status::Paused);
    let staged = crate::store::staged_listen(&rig.server, listen)
        .unwrap()
        .unwrap();
    assert_eq!(staged.ended.unwrap().end_reason, EndReason::OutputLost);
    // No track is to blame.
    assert!(
        crate::store::queue(&rig.server, KITCHEN)
            .unwrap()
            .iter()
            .all(|entry| entry.failed_reason.is_none())
    );

    // It went off meanwhile: play says so, from when it first failed.
    device.fake.unreachable(true);
    rig.wait(5_000);
    device.resume(&mut rig);
    let now = device.player.state().output_failing.unwrap();
    assert_eq!(
        (now.reason, now.source, now.since_ms),
        (
            Some(OutputProblemReason::Unreachable),
            None,
            failing.since_ms
        )
    );
    assert_eq!(device.player.status(), Status::Paused);

    device.fake.unreachable(false);
    device.resume(&mut rig);
    device.pass(&mut rig, 5_000);
    assert_eq!(device.player.state().output_failing, None);
    let onward = device.player.open_listen().unwrap();
    let staged = crate::store::staged_listen(&rig.server, onward)
        .unwrap()
        .unwrap();
    assert_eq!(
        (staged.started.continues, staged.started.start_position_ms),
        (Some(listen), 10_000)
    );

    // The server's own output that goes away says it was lost, and nothing
    // more of why.
    rig.play(0);
    rig.pass(1_000);
    rig.fake.lose_output();
    rig.tick();
    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(
        (failing.reason, failing.source),
        (Some(OutputProblemReason::Lost), None)
    );
}

#[test]
fn a_renderer_is_told_what_each_track_is_as_it_is_loaded_and_queued() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.fake.gapless();
    device.play(&mut rig, 2);
    let expected = |title: &str, ms: u64, mime: &str| TrackMeta {
        title: Some(title.to_owned()),
        artist: Some("Moss Arcade".to_owned()),
        album: Some("Tin Weather".to_owned()),
        duration_ms: Some(ms),
        art_id: None,
        mime: Some(mime.to_owned()),
        size_bytes: 1000,
        sample_rate_hz: Some(44_100),
        bit_depth: Some(16),
        channels: Some(2),
    };
    assert_eq!(
        device.fake.metas(),
        [
            expected("Interlude", 25_000, "audio/flac"),
            expected("Salt Road", 200_000, "audio/mpeg"),
        ]
    );
}

#[test]
fn progress_holds_while_renderer_waits_and_skips_stale_coarse_ticks() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.fake.set_waiting(true);

    let request = rig.request("playback.play");
    let done = device
        .player
        .play(
            request,
            PlayTracks {
                tracks: rig.tracks.clone(),
                start: Some(0),
                context: (ContextKind::Album, None),
                actor: None,
                shuffle: None,
                known: false,
            },
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    let entry = device.player.state().current.unwrap().entry_id;
    assert_eq!(device.player.status(), Status::Playing);
    assert!(done.events.contains(&PlayerEvent::Progress {
        entry,
        position_ms: 0,
        playing: false,
    }));

    // While still waiting, periodic progress ticks stay paused at 0.
    rig.wait(1_000);
    let events = device.tick(&rig);
    assert!(events.contains(&PlayerEvent::Progress {
        entry,
        position_ms: 0,
        playing: false,
    }));

    // Once the device actually starts advancing, progress wakes immediately.
    device.fake.advance(1_000);
    device.fake.set_waiting(false);
    rig.wait(200);
    let events = device.tick(&rig);
    assert!(events.contains(&PlayerEvent::Progress {
        entry,
        position_ms: 1_000,
        playing: true,
    }));

    // If the 1 s tick fires slightly before the device's next poll arrives,
    // the unchanged position is skipped instead of snapping clients back.
    rig.wait(1_000);
    let events = device.tick(&rig);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Progress { .. }))
    );

    // As soon as the next poll advances frames, the very next tick emits it.
    device.fake.advance(1_000);
    rig.wait(200);
    let events = device.tick(&rig);
    assert!(events.contains(&PlayerEvent::Progress {
        entry,
        position_ms: 2_000,
        playing: true,
    }));

    // If a device genuinely stalls past 2 s, the position is emitted again.
    rig.wait(2_000);
    let events = device.tick(&rig);
    assert!(events.contains(&PlayerEvent::Progress {
        entry,
        position_ms: 2_000,
        playing: true,
    }));
}

#[test]
fn unload_and_output_loss_while_waiting_never_emit_playing_true() {
    let mut rig = Rig::new();
    let mut device = Device::restore(&rig);
    device.fake.set_waiting(true);
    device.play(&mut rig, 0);
    let first = device.player.state().current.unwrap().entry_id;

    // Skipping while waiting unloads the first span (span -> 0) and loads the
    // second; neither transition may emit playing: true for the old entry.
    let request = rig.request("playback.skip");
    let skipped = device
        .player
        .skip(
            request,
            first,
            Direction::Next,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert!(
        !skipped
            .events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Progress { playing: true, .. }))
    );

    // Losing the output while waiting (with waiting cleared on failure) must
    // not emit playing: true before the player handles the loss.
    device.fake.set_waiting(false);
    device.fake.lose_output();
    let events = device.tick(&rig);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Progress { playing: true, .. }))
    );

    // Shutdown while waiting must not leave a trailing playing: true progress.
    device.fake.set_waiting(true);
    device.play(&mut rig, 0);
    let stopped = device.player.shutdown(&rig.server).unwrap();
    assert!(
        !stopped
            .iter()
            .any(|e| matches!(e, PlayerEvent::Progress { playing: true, .. }))
    );
}
