use super::*;
use crate::external::mock::Mock;

struct Rig {
    mock: Mock,
    devices: watch::Sender<Devices>,
    output: UpnpBackend,
    actor: Actor,
    audio: tempfile::TempPath,
    facts: FileFacts,
    meta: TrackMeta,
    clock: Instant,
}
impl Rig {
    async fn new(fixed: bool) -> Self {
        Self::with_timing(fixed, Timing::default()).await
    }
    async fn with_timing(fixed: bool, timing: Timing) -> Self {
        let mock = Mock::new().await;
        let mut device = mock.device().await;
        device.fixed_volume = fixed;
        let id = device.player_id;
        let (devices, snapshot) = watch::channel(Devices::from([(id, device)]));
        let (output, actor) = UpnpBackend::prepare_actor(
            id,
            snapshot,
            "127.0.0.1:4747".parse().unwrap(),
            StreamTokens::default(),
            timing,
        )
        .unwrap();
        let audio = tempfile::Builder::new()
            .suffix(".flac")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(&audio, b"media").unwrap();
        let facts = FileFacts::of(&std::fs::metadata(&audio).unwrap());
        let meta = TrackMeta {
            title: Some("A & B <take>".into()),
            artist: Some("The Paper Dial".into()),
            album: Some("Glass Minutes".into()),
            mime: Some("audio/flac".into()),
            duration_ms: Some(60000),
            size_bytes: facts.size_bytes,
            sample_rate_hz: Some(44100),
            bit_depth: Some(24),
            channels: Some(2),
            art_id: Some(id),
        };
        Self {
            mock,
            devices,
            output,
            actor,
            audio,
            facts,
            meta,
            clock: Instant::now(),
        }
    }
    async fn flush(&mut self) {
        while let Ok(cmd) = self.actor.commands.try_recv() {
            self.actor.control(cmd).await;
        }
    }
    async fn flush_at_clock(&mut self) {
        while let Ok(cmd) = self.actor.commands.try_recv() {
            self.actor.control_at(cmd, || self.clock).await;
        }
    }
    async fn load(&mut self, start: u64) {
        self.output
            .load(&self.audio, self.facts, &self.meta, start, 1)
            .unwrap();
        self.output.play();
        self.flush().await;
        self.clock = Instant::now();
    }
    async fn poll(&mut self, ms: u64) {
        self.clock += Duration::from_millis(ms);
        self.actor.poll(|| self.clock).await;
    }
    async fn playing(&mut self) {
        self.mock.set("RelTime", "00:00:00");
        self.mock.set("CurrentTransportState", "PLAYING");
        self.poll(0).await;
    }
    fn uri(&self) -> String {
        self.mock.firmware.lock().unwrap().info["TrackURI"].clone()
    }
    fn live(&self, uri: &str) -> bool {
        self.output
            .tokens
            .lookup(uri.rsplit('/').nth(1).unwrap())
            .is_some()
    }
    async fn queue(&mut self) -> String {
        assert!(
            self.output
                .queue_next(&self.audio, self.facts, &self.meta, 2)
                .unwrap()
                .is_some()
        );
        self.flush().await;
        self.mock.firmware.lock().unwrap().next.clone()
    }
    fn calls(&self, name: &str, field: &str) -> Vec<String> {
        self.mock
            .firmware
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, a)| a[field].clone())
            .collect()
    }
}

#[tokio::test]
async fn startup_eof_is_ignored_and_initial_seek_samples_settle() {
    let mut r = Rig::new(false).await;
    r.load(20000).await;
    assert!(r.live(&r.uri()));
    r.poll(800).await;
    assert!(r.output.drain().is_empty());
    assert_eq!(r.output.progress().played, Played::Millis(0));
    r.playing().await;
    assert_eq!(r.calls("Seek", "Target"), ["00:00:20"]);
    assert!(matches!(
        r.output.drain().as_slice(),
        [Event::Began { span: 1, .. }]
    ));
    r.mock.set("RelTime", "00:01:00");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(0));
    r.mock.set("RelTime", "00:00:22");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(2000));
    let next = r.queue().await;
    r.output.seek(1, 10000, 3).unwrap();
    assert!(!r.live(&next));
    r.flush().await;
    assert_eq!(r.calls("Seek", "Target"), ["00:00:20", "00:00:10"]);
    assert_eq!(
        r.calls("SetNextAVTransportURI", "NextURI").last().unwrap(),
        ""
    );
    // The ordinary seek's settling window starts with its control response.
    r.clock = Instant::now();
    r.poll(500).await;
    assert_eq!(r.output.progress().played, Played::Millis(0));
    r.mock.set("RelTime", "00:00:12");
    r.poll(1500).await;
    assert_eq!(r.output.progress().played, Played::Millis(2000));
    let metadata = r
        .calls("SetAVTransportURI", "CurrentURIMetaData")
        .pop()
        .unwrap();
    let doc = roxmltree::Document::parse(&metadata).unwrap();
    let node = |n| doc.descendants().find(|v| v.has_tag_name(n)).unwrap();
    assert_eq!(node("title").text(), Some("A & B <take>"));
    assert_eq!(
        node("albumArtURI").text().unwrap().rsplit('/').next(),
        Some("cover.jpg")
    );
    let res = node("res");
    assert_eq!(res.attribute("duration"), Some("0:01:00"));
    assert_eq!(
        res.attribute("protocolInfo"),
        Some(format!("http-get:*:audio/flac:{}", upnp::FEATURES).as_str())
    );
    for (key, value) in [
        ("size", "5"),
        ("sampleFrequency", "44100"),
        ("bitsPerSample", "24"),
        ("nrAudioChannels", "2"),
    ] {
        assert_eq!(res.attribute(key), Some(value));
    }
}

#[tokio::test]
async fn no_pull_names_the_hub_and_releases_the_capability() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    let uri = r.uri();
    r.poll(5001).await;
    let error = r.output.lost().unwrap();
    assert_eq!(
        error.fault.unwrap().reason,
        OutputProblemReason::Unreachable
    );
    assert!(error.message.contains("http://127.0.0.1:4747"));
    assert!(!r.live(&uri));
}

#[tokio::test]
async fn queued_uri_is_live_for_prefetch_and_changes_spans_before_its_clock_resets() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    let first = r.uri();
    let next = r.queue().await;
    assert_ne!(next, first);
    assert!(r.live(&next));
    r.mock.set("RelTime", "00:00:59");
    r.poll(59000).await;
    r.mock.set("TrackURI", &next);
    r.poll(1000).await;
    assert!(!r.output.progress().waiting);
    assert!(!r.output.cancel_next());
    assert!(matches!(
        r.output.drain().as_slice(),
        [
            Event::Ended {
                span: 1,
                played: Played::Millis(60000),
                end: End::Joined { next: 2 },
                ..
            },
            Event::Began { span: 2, .. }
        ]
    ));
    assert!(!r.live(&first));
    assert!(r.live(&next));
    assert_eq!(r.output.progress().played, Played::Millis(0));
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(1000));
    // Some devices reset RelTime on Stop. The last playing sample still proves EOF.
    r.mock.set("RelTime", "00:00:59");
    r.poll(59000).await;
    r.mock.set("RelTime", "00:00:00");
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(0).await;
    assert!(matches!(
        r.output.drain().as_slice(),
        [Event::Ended {
            span: 2,
            played: Played::Millis(60000),
            end: End::Drained,
            ..
        }]
    ));
    assert!(!r.live(&next));
    assert!(r.output.lost().is_none());
}

#[tokio::test]
async fn takeover_releases_both_tracks_without_stopping_the_new_source() {
    for (key, value, source) in [
        ("PlayMedium", "Airplay", Some("AirPlay")),
        ("PlayMedium", "SPOTIFY", Some("Spotify")),
        ("TrackURI", "http://127.0.0.1/other", None),
        ("CurrentTransportState", "STOPPED", None),
        ("CurrentTransportState", "NO_MEDIA_PRESENT", None),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.mock.set("RelTime", "00:00:03");
        r.poll(3000).await;
        r.output.drain();
        let first = r.uri();
        let next = r.queue().await;
        r.mock.set(key, value);
        r.poll(0).await;
        let fault = r.output.lost().unwrap().fault.unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), source);
        assert!(!r.live(&first));
        assert!(!r.live(&next));
        let progress = r.output.progress();
        assert_eq!(progress.span, 1);
        assert_eq!(progress.played, Played::Millis(3000));
        assert!(progress.lost.is_some());
        assert!(matches!(
            r.output.drain().as_slice(),
            [Event::Ended { span: 2, .. }]
        ));
        r.output.unload();
        assert!(matches!(
            r.output.drain().as_slice(),
            [Event::Ended {
                span: 1,
                played: Played::Millis(3000),
                end: End::Replaced,
                ..
            }]
        ));
        r.flush().await;
        assert!(r.calls("Stop", "InstanceID").is_empty());
    }
}

#[tokio::test]
async fn polling_reports_remote_controls_and_absorbs_stale_local_echoes() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    r.output.pause();
    r.output.set_output_volume(0.65, true, VolumeAsked::BOTH);
    r.flush().await;
    r.poll(0).await;
    assert!(r.output.drain().is_empty());
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.mock.set("CurrentVolume", "65");
    r.poll(0).await;
    r.mock.set("CurrentMute", "1");
    r.poll(0).await;
    assert!(r.output.drain().is_empty());
    assert_eq!(r.calls("SetVolume", "DesiredVolume"), ["65"]);
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    r.output.play();
    r.flush().await;
    r.poll(0).await;
    r.playing().await;
    assert!(r.output.drain().is_empty());
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.mock.set("CurrentVolume", "45");
    r.poll(0).await;
    assert_eq!(
        r.output.drain(),
        [
            Event::RemotePaused,
            Event::RemoteVolume {
                volume: 0.45,
                muted: true
            }
        ]
    );
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("CurrentMute", "0");
    r.poll(0).await;
    assert_eq!(
        r.output.drain(),
        [
            Event::RemoteResumed,
            Event::RemoteVolume {
                volume: 0.45,
                muted: false
            }
        ]
    );
}

#[tokio::test]
async fn a_mute_after_a_poll_keeps_the_reported_volume_and_supersedes_the_mute() {
    let mut r = Rig::new(false).await;
    r.output.drain();
    r.mock.set("CurrentVolume", "45");
    r.mock.set("CurrentMute", "0");
    r.poll(0).await;
    r.output.set_output_volume(
        0.30,
        true,
        VolumeAsked {
            volume: false,
            muted: true,
        },
    );
    assert_eq!(
        r.output.drain(),
        [Event::RemoteVolume {
            volume: 0.45,
            muted: true
        }]
    );
}

#[tokio::test]
async fn fixed_output_keeps_its_volume_and_drop_revokes_before_stop_runs() {
    let mut r = Rig::new(true).await;
    r.load(0).await;
    r.output.set_output_volume(0.2, true, VolumeAsked::BOTH);
    r.flush().await;
    assert!(r.calls("SetVolume", "DesiredVolume").is_empty());
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    let token = r.uri().rsplit('/').nth(1).unwrap().to_owned();
    let tokens = r.output.tokens.clone();
    drop(r.output);
    assert!(tokens.lookup(&token).is_none());
    let stop = r.actor.commands.recv().await.unwrap();
    r.actor.control(stop).await;
    assert_eq!(
        r.mock.firmware.lock().unwrap().calls.last().unwrap().0,
        "Stop"
    );
}

#[tokio::test]
async fn a_blocked_soap_call_does_not_delay_skip_or_republish_a_cancelled_track() {
    use crate::external::mock::PlayGate;
    let r = Rig::new(false).await;
    let gate = Arc::new(PlayGate::default());
    r.mock.firmware.lock().unwrap().play_gate = Some(gate.clone());
    let (mut actor_output, _) = UpnpBackend::new(
        &Handle::current(),
        r.output.id,
        r.devices.subscribe(),
        r.output.listener,
        r.output.tokens.clone(),
        Timing::default(),
    )
    .unwrap();
    actor_output
        .load(&r.audio, r.facts, &r.meta, 0, 10)
        .unwrap();
    actor_output.play();
    tokio::time::timeout(Duration::from_secs(60), gate.entered.notified())
        .await
        .unwrap();
    let uri = r.uri();
    assert!(r.live(&uri));
    actor_output
        .queue_next(&r.audio, r.facts, &r.meta, 11)
        .unwrap();
    actor_output.unload();
    assert!(!r.live(&uri));
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(60), gate.stopped.notified())
        .await
        .unwrap();
    assert!(r.calls("SetNextAVTransportURI", "NextURI").is_empty());
}

#[tokio::test]
async fn seek_names_the_span_even_if_the_device_just_joined() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let first = r.uri();
    let next = r.queue().await;
    r.mock.set("TrackURI", &next);
    r.poll(0).await;
    r.output.seek(1, 8000, 3).unwrap();
    assert!(!r.live(&first) && !r.live(&next));
    r.flush().await;
    r.playing().await;
    assert_ne!(r.uri(), first);
    assert!(r.live(&r.uri()));
    assert_eq!(r.calls("Seek", "Target"), ["00:00:08"]);
    r.output.seek(3, 4000, 4).unwrap();
    r.output.seek(4, 7000, 5).unwrap();
    r.flush().await;
    r.poll(0).await;
    assert_eq!(r.calls("Seek", "Target").last().unwrap(), "00:00:07");
    assert_eq!(r.output.progress().span, 5);
}

#[tokio::test]
async fn only_known_inputs_take_the_renderer_and_unknown_media_can_drain() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    for medium in ["THIRD-DLNA", "Future firmware value"] {
        r.mock.set("PlayMedium", medium);
        r.poll(1000).await;
        assert!(r.output.lost().is_none());
    }
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(60000).await;
    assert!(r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
    for (medium, name) in [
        ("AUX", "Line In"),
        ("TuneIn", "TuneIn"),
        ("tidalconnect", "Tidal"),
        ("QOBUZ", "Qobuz"),
        ("Amazon Music", "Amazon Music"),
    ] {
        let info = upnp::Info {
            medium: medium.into(),
            ..Default::default()
        };
        assert_eq!(info.external_source().as_deref(), Some(name));
    }
}

#[tokio::test]
async fn prepared_track_is_advertised_after_playing_and_a_missed_join_drains() {
    let mut r = Rig::new(false).await;
    r.output.load(&r.audio, r.facts, &r.meta, 0, 1).unwrap();
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    let next = lock(&r.output.shared)
        .loaded()
        .unwrap()
        .next
        .as_ref()
        .unwrap()
        .track
        .uri
        .clone();
    r.output.play();
    r.flush().await;
    assert!(r.calls("SetNextAVTransportURI", "NextURI").is_empty());
    assert!(!r.live(&next));
    r.poll(100).await;
    r.playing().await;
    assert!(r.live(&next));
    assert_eq!(r.calls("SetNextAVTransportURI", "NextURI"), [next.as_str()]);
    r.output.drain();
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(60000).await;
    assert!(matches!(
        r.output.drain().as_slice(),
        [
            Event::Ended {
                span: 1,
                played: Played::Millis(60000),
                end: End::Drained,
                ..
            },
            Event::Ended {
                span: 2,
                played: Played::Millis(0),
                end: End::Replaced,
                ..
            }
        ]
    ));
    assert!(r.output.lost().is_none());
    assert!(!r.live(&next));
    assert!(!r.live(&r.uri()));
}

#[tokio::test]
async fn successful_poll_resets_the_failure_window_and_buffering_has_its_own_deadline() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    let uri = r.uri();
    let (file, _) = r
        .output
        .tokens
        .lookup(uri.rsplit('/').nth(1).unwrap())
        .unwrap();
    file.audio_hits
        .store(1, std::sync::atomic::Ordering::Relaxed);
    r.poll(29000).await;
    assert!(r.output.lost().is_none());
    r.playing().await;
    let fail = |mock: &Mock, b| mock.firmware.lock().unwrap().bad_info = b;
    fail(&r.mock, true);
    r.poll(0).await;
    r.poll(17000).await;
    assert!(r.live(&uri));
    fail(&r.mock, false);
    r.poll(1000).await;
    fail(&r.mock, true);
    r.poll(1000).await;
    r.poll(17000).await;
    assert!(r.output.lost().is_none());
    r.poll(1000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::Lost
    );
    assert!(!r.live(&uri));
    fail(&r.mock, false);
    r.mock.set("CurrentTransportState", "STOPPED");
    r.load(0).await;
    lock(&r.output.shared)
        .loaded()
        .unwrap()
        .current
        .file
        .audio_hits
        .store(1, std::sync::atomic::Ordering::Relaxed);
    r.poll(31000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::Lost
    );
}

#[tokio::test]
async fn nonfatal_control_faults_reconcile_and_a_failed_clear_cannot_abort_a_seek() {
    let mut r = Rig::new(false).await;
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .extend(["Play", "Pause", "SetVolume", "SetMute"].map(str::to_owned));
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    let next = r.queue().await;
    r.output.pause();
    r.output.set_output_volume(0.65, true, VolumeAsked::BOTH);
    r.flush().await;
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    r.poll(5000).await;
    let events = r.output.drain();
    assert!(events.contains(&Event::RemoteResumed));
    assert!(events.contains(&Event::RemoteVolume {
        volume: 0.3,
        muted: false
    }));
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("SetNextAVTransportURI".into());
    r.output.seek(1, 10000, 3).unwrap();
    r.flush().await;
    assert_eq!(r.calls("Seek", "Target"), ["00:00:10"]);
    assert!(r.output.lost().is_none());
    assert!(!r.live(&next));
    assert!(r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            span: 2,
            played: Played::Millis(0),
            end: End::Replaced,
            ..
        }
    )));
}

#[tokio::test]
async fn an_ignored_startup_pause_and_clamped_volume_reconcile_after_settling() {
    let mut r = Rig::new(false).await;
    r.load(500).await;
    r.output.pause();
    r.flush().await;
    r.poll(750).await;
    r.playing().await;
    assert!(
        r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. }))
    );
    assert!(r.calls("Seek", "Target").is_empty());
    r.output.set_output_volume(0.65, false, VolumeAsked::BOTH);
    r.flush().await;
    r.mock.set("CurrentVolume", "60");
    r.poll(500).await;
    assert!(r.output.drain().is_empty());
    r.poll(5000).await;
    let events = r.output.drain();
    assert!(events.contains(&Event::RemoteResumed));
    assert!(events.contains(&Event::RemoteVolume {
        volume: 0.6,
        muted: false
    }));
    r.mock.set("CurrentVolume", "40");
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    assert!(r.output.drain().contains(&Event::RemotePaused));
    assert!(r.output.lost().is_none());
}

#[tokio::test]
async fn a_startup_pause_can_outlast_the_pull_deadline_and_still_follow_playback() {
    let mut r = Rig::new(false).await;
    r.output.load(&r.audio, r.facts, &r.meta, 0, 1).unwrap();
    r.output.play();
    r.output.pause();
    r.flush().await;
    r.poll(35000).await;
    assert!(r.output.lost().is_none());
    assert!(r.live(&r.uri()));
    r.playing().await;
    let events = r.output.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. }))
    );
    assert!(events.contains(&Event::RemoteResumed));
}

#[tokio::test]
async fn a_remote_skip_never_credits_the_unheard_tail_and_carry_expires() {
    let mut r = Rig::new(false).await;
    // The device supplies the duration when the catalogue has none.
    r.meta.duration_ms = None;
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    r.mock.set("RelTime", "00:00:05");
    r.poll(5000).await;
    let next = r.queue().await;
    r.mock.set("TrackURI", &next);
    r.poll(1000).await;
    assert!(matches!(
        r.output.drain().as_slice(),
        [
            Event::Ended {
                span: 1,
                played: Played::Millis(5000),
                end: End::Skipped { next: 2 },
                ..
            },
            Event::Began { span: 2, .. }
        ]
    ));
    r.mock.set("RelTime", "00:00:06");
    r.poll(2000).await;
    assert_eq!(r.output.progress().played, Played::Millis(0));
    r.poll(4000).await;
    assert_eq!(r.output.progress().played, Played::Millis(6000));
}

#[tokio::test]
async fn remote_seeks_move_the_cursor_without_counting_unheard_audio() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    r.mock.set("RelTime", "00:00:59");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(1000));
    assert_eq!(
        r.output.drain(),
        [Event::RemoteSeek {
            span: 1,
            played: Played::Millis(1000),
            position_ms: 59000
        }]
    );
    r.mock.set("RelTime", "00:00:05");
    r.poll(1000).await;
    assert_eq!(
        r.output.drain(),
        [Event::RemoteSeek {
            span: 1,
            played: Played::Millis(1000),
            position_ms: 5000
        }]
    );
    r.mock.set("RelTime", "00:00:06");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(2000));
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(0).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
}

#[tokio::test]
async fn each_unheard_prepared_span_ends_once() {
    for operation in ["cancel", "unload", "load", "seek", "fault"] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.output.drain();
        if operation == "fault" {
            r.mock
                .firmware
                .lock()
                .unwrap()
                .faults
                .insert("SetNextAVTransportURI".into());
        }
        r.queue().await;
        match operation {
            "cancel" => assert!(r.output.cancel_next()),
            "unload" => r.output.unload(),
            "load" => {
                r.output.load(&r.audio, r.facts, &r.meta, 0, 3).unwrap();
            }
            "seek" => r.output.seek(1, 9000, 3).unwrap(),
            _ => {}
        }
        r.output.unload();
        r.flush().await;
        let events = r.output.drain();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e,
                    Event::Ended {
                        span: 2,
                        played: Played::Millis(0),
                        end: End::Replaced,
                        ..
                    }
                ))
                .count(),
            1,
            "{operation}: {events:?}"
        );
    }
}

#[tokio::test]
async fn seeking_a_paused_device_begins_the_new_span_only_on_resume() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.drain();
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    r.output.drain();
    r.output.seek(1, 10000, 3).unwrap();
    r.flush().await;
    r.mock.set("RelTime", "00:00:10");
    r.poll(3000).await;
    assert!(
        r.output
            .drain()
            .iter()
            .all(|e| !matches!(e, Event::Began { span: 3, .. }))
    );
    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(1000).await;
    assert!(
        r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::Began { span: 3, .. }))
    );
    assert_eq!(r.calls("Seek", "Target"), ["00:00:10"]);
}

#[tokio::test]
async fn restore_before_discovery_tracks_reappearance_idle_volume_and_coalesces_drags() {
    let mut r = Rig::new(false).await;
    let snapshot = r.devices.send_replace(Devices::default());
    (r.output, r.actor) = UpnpBackend::prepare_actor(
        r.output.id,
        r.devices.subscribe(),
        r.output.listener,
        StreamTokens::default(),
        Timing::default(),
    )
    .unwrap();
    assert_eq!(
        r.output
            .load(&r.audio, r.facts, &r.meta, 0, 1)
            .unwrap_err()
            .fault
            .unwrap()
            .reason,
        OutputProblemReason::Unreachable
    );
    r.devices.send_replace(snapshot);
    r.poll(0).await;
    assert_eq!(
        r.output.drain(),
        [Event::RemoteVolume {
            volume: 0.3,
            muted: false
        }]
    );
    for v in 0..=100 {
        r.output
            .set_output_volume(v as f32 / 100., v % 2 == 0, VolumeAsked::BOTH);
    }
    r.flush().await;
    assert_eq!(r.calls("SetVolume", "DesiredVolume"), ["100"]);
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    let replacement = Mock::new().await;
    let device = replacement.device().await;
    r.devices
        .send_replace(Devices::from([(device.player_id, device)]));
    r.load(0).await;
    assert!(!replacement.firmware.lock().unwrap().info["TrackURI"].is_empty());
    assert!(r.calls("SetAVTransportURI", "CurrentURI").is_empty());
}

#[tokio::test]
async fn a_device_address_change_reissues_both_grants_and_resumes_the_same_span() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:05");
    r.poll(5000).await;
    r.output.drain();
    let first = r.uri();
    let second = r.queue().await;
    let ip = "127.0.0.2".parse().unwrap();
    r.devices.send_modify(|devices| {
        devices
            .values_mut()
            .next()
            .unwrap()
            .control
            .device
            .renderer_ip = ip
    });
    r.poll(1000).await;
    let renewed = r.uri();
    assert_ne!(first, renewed);
    assert!(!r.live(&first) && !r.live(&second));
    let grant = r
        .output
        .tokens
        .lookup(renewed.rsplit('/').nth(1).unwrap())
        .unwrap()
        .0;
    assert_eq!(grant.allowed_audio_ip, ip);
    r.poll(1000).await;
    let next = r.mock.firmware.lock().unwrap().next.clone();
    assert_ne!(next, second);
    assert!(r.live(&next));
    assert_eq!(r.calls("Seek", "Target"), ["00:00:05"]);
    assert_eq!(r.output.progress().played, Played::Millis(5000));
    assert!(r.output.drain().is_empty());
}

#[tokio::test]
async fn the_first_second_after_a_hub_resume_is_heard_without_a_seek() {
    let mut r = Rig::new(false).await;
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );
    r.load(0).await;
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(1)
    );
    r.playing().await;
    r.output.drain();
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );
    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(1000));
    assert!(r.output.drain().is_empty());
}

#[tokio::test]
async fn fractional_initial_and_explicit_seeks_accept_the_rounded_device_clock() {
    for initial in [true, false] {
        let mut r = Rig::new(false).await;
        r.load(if initial { 20700 } else { 0 }).await;
        r.playing().await;
        if !initial {
            r.output.seek(1, 20700, 3).unwrap();
            r.flush().await;
        }
        assert_eq!(r.calls("Seek", "Target"), ["00:00:20"]);
        r.mock.set("RelTime", "00:00:20");
        r.poll(2000).await;
        assert_eq!(r.output.progress().played, Played::Millis(0));
        r.mock.set("RelTime", "00:00:21");
        r.poll(1000).await;
        assert_eq!(r.output.progress().played, Played::Millis(300));
        assert!(
            !r.output
                .drain()
                .iter()
                .any(|e| matches!(e, Event::RemoteSeek { .. }))
        );
    }
}

#[tokio::test]
async fn a_natural_join_can_cross_a_poll_gap_or_a_rounded_catalogue_duration() {
    for (last, elapsed, expected) in [("00:00:49", 49000, 60000), ("00:01:01", 61000, 61000)] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.output.drain();
        let next = r.queue().await;
        r.mock.set("RelTime", last);
        r.poll(elapsed).await;
        r.mock.set("TrackURI", &next);
        r.poll(60000u64.saturating_sub(elapsed)).await;
        assert!(matches!(r.output.drain().as_slice(), [
            Event::Ended { span: 1, played, end: End::Joined {next: 2}, .. },
            Event::Began {span: 2, ..}
        ] if *played == Played::Millis(expected)));
    }
}

#[tokio::test]
async fn one_failed_discovery_probe_keeps_the_endpoint_for_controls() {
    let mut r = Rig::new(false).await;
    r.devices
        .send_modify(|d| d.values_mut().next().unwrap().reachable = false);
    r.load(0).await;
    r.playing().await;
    r.output.pause();
    r.flush().await;
    r.output.seek(1, 2000, 3).unwrap();
    r.flush().await;
    r.output.unload();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID"), ["0"]);
    assert_eq!(r.calls("Seek", "Target"), ["00:00:02"]);
    assert_eq!(r.calls("Stop", "InstanceID"), ["0"]);
}

#[tokio::test]
async fn a_rejected_seek_follows_the_device_position_and_keeps_the_grant() {
    for initial in [true, false] {
        let mut r = Rig::new(false).await;
        r.mock.firmware.lock().unwrap().faults.insert("Seek".into());
        r.load(if initial { 30000 } else { 0 }).await;
        r.playing().await;
        if !initial {
            r.output.seek(1, 30000, 3).unwrap();
            r.flush().await;
        }
        r.mock.set("RelTime", "00:00:01");
        r.poll(1000).await;
        assert!(r.output.lost().is_none());
        assert!(r.live(&r.uri()));
        assert!(r.output.drain().iter().any(|e| matches!(
            e,
            Event::RemoteSeek {
                position_ms: 1000,
                played: Played::Millis(0),
                ..
            }
        )));
        r.mock.set("RelTime", "00:00:02");
        r.poll(1000).await;
        assert_eq!(r.output.progress().played, Played::Millis(1000));
    }
}

#[tokio::test]
async fn an_offline_volume_request_is_reconciled_when_the_endpoint_returns() {
    for already_queued in [false, true] {
        let mut r = Rig::new(false).await;
        r.poll(0).await;
        let real = r.output.drain();
        assert!(matches!(real.as_slice(), [Event::RemoteVolume { .. }]));
        if already_queued {
            r.output.set_output_volume(0.8, true, VolumeAsked::BOTH);
        }
        let snapshot = r.devices.send_replace(Devices::new());
        if !already_queued {
            r.output.set_output_volume(0.8, true, VolumeAsked::BOTH);
        }
        r.flush().await;
        r.devices.send_replace(snapshot);
        r.poll(1000).await;
        assert_eq!(r.output.drain(), real);
        assert!(r.calls("SetVolume", "DesiredVolume").is_empty());
    }
}

#[tokio::test]
async fn sticky_spotify_active_does_not_block_dlna_or_mask_airplay() {
    let mut r = Rig::new(false).await;
    r.mock.set("PlayMedium", "THIRD-DLNA");
    r.mock.set("SpotifyActive", "1");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert!(r.output.lost().is_none());
    assert_eq!(r.output.progress().played, Played::Millis(1000));

    // When AirPlay actually takes over while SpotifyActive is still set,
    // PlayMedium wins and reports AirPlay rather than Spotify.
    r.mock.set("PlayMedium", "AIRPLAY");
    r.mock.set("TrackURI", "wiimu_airplay");
    r.poll(1000).await;
    let lost = r.output.lost().unwrap();
    assert_eq!(lost.fault.unwrap().source.as_deref(), Some("AirPlay"));

    // Without PlayMedium, SpotifyActive still identifies Spotify.
    let info = upnp::Info {
        spotify_active: true,
        ..Default::default()
    };
    assert_eq!(info.external_source().as_deref(), Some("Spotify"));
    let spotify_uri = upnp::Info {
        medium: "NONE".into(),
        uri: "spotify:track:123".into(),
        spotify_active: true,
        ..Default::default()
    };
    assert_eq!(spotify_uri.external_source().as_deref(), Some("Spotify"));
}

#[tokio::test]
async fn progress_waits_through_startup_priming_and_slow_seek_and_handles_jitter() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    assert!(r.output.progress().waiting);

    // WiiM can report PLAYING at RelTime 00:00:00 while priming its buffer.
    r.playing().await;
    assert!(r.output.progress().waiting);
    r.poll(1000).await;
    assert!(r.output.progress().waiting);

    // Once RelTime advances to 00:00:01, waiting clears.
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    let p = r.output.progress();
    assert!(!p.waiting);
    assert_eq!(p.played, Played::Millis(1000));

    // Whole-second boundary jitter (same RelTime across 1 s, then +2 s on the
    // next poll) credits both seconds without falling behind.
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(1000));
    r.mock.set("RelTime", "00:00:03");
    r.poll(1000).await;
    assert_eq!(r.output.progress().played, Played::Millis(3000));

    // A slow seek holds waiting and tolerates stale RelTime up to 3 s,
    // settling early as soon as RelTime reaches the target.
    r.output.seek(1, 30000, 3).unwrap();
    r.flush().await;
    r.clock = Instant::now();
    assert!(r.output.progress().waiting);
    r.mock.set("RelTime", "00:00:03");
    r.poll(2000).await;
    assert!(r.output.progress().waiting);
    assert!(
        !r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::RemoteSeek { .. }))
    );
    r.mock.set("RelTime", "00:00:31");
    r.poll(500).await;
    assert!(!r.output.progress().waiting);
    assert_eq!(r.output.progress().played, Played::Millis(1000));

    // A backward seek with RelTime frozen at the old position does not settle early.
    r.mock.set("RelTime", "00:00:40");
    r.poll(9000).await;
    r.output.drain();
    r.output.seek(3, 37000, 4).unwrap();
    r.flush().await;
    r.clock = Instant::now();
    r.poll(2000).await;
    assert!(r.output.progress().waiting);
    assert!(
        !r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::RemoteSeek { .. }))
    );
    r.mock.set("RelTime", "00:00:37");
    r.poll(500).await;
    assert!(r.output.progress().waiting);
    r.mock.set("RelTime", "00:00:38");
    r.poll(1000).await;
    assert!(!r.output.progress().waiting);

    // Advancing to a prepared track never re-enters waiting.
    let next = r.queue().await;
    r.mock.set("TrackURI", &next);
    r.poll(1000).await;
    assert!(!r.output.progress().waiting);
    assert_eq!(r.output.progress().span, 2);
}

#[tokio::test]
async fn taking_over_an_external_source_stops_it_before_loading() {
    // 1. Device already reported an external source via discovery.
    let mut r = Rig::new(false).await;
    r.devices.send_modify(|map| {
        map.get_mut(&r.output.id).unwrap().external_source = Some("Spotify".into());
    });
    r.load(0).await;
    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(calls, ["Stop", "SetAVTransportURI", "Play"]);

    // 2. Normal track switch while Ritornel owns the device sends no Stop.
    r.devices.send_modify(|map| {
        map.get_mut(&r.output.id).unwrap().external_source = None;
    });
    r.mock.firmware.lock().unwrap().calls.clear();
    r.load(0).await;
    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(calls, ["SetAVTransportURI", "Play"]);

    // 3. After a TakenOver fault, load stops the competing source even when
    // discovery also reported external_source, and clears the flag so a
    // subsequent normal switch sends no Stop.
    r.playing().await;
    r.mock.set("PlayMedium", "SPOTIFY");
    r.poll(1000).await;
    assert!(r.output.lost().is_some());
    r.output.unload();
    r.flush().await;
    r.devices.send_modify(|map| {
        map.get_mut(&r.output.id).unwrap().external_source = Some("Spotify".into());
    });
    r.mock.firmware.lock().unwrap().calls.clear();
    r.load(0).await;
    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(calls, ["Stop", "SetAVTransportURI", "Play"]);

    r.devices.send_modify(|map| {
        map.get_mut(&r.output.id).unwrap().external_source = None;
    });
    r.mock.firmware.lock().unwrap().calls.clear();
    r.load(0).await;
    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(calls, ["SetAVTransportURI", "Play"]);
}

#[tokio::test]
async fn one_of_volume_and_mute_is_sent_alone_and_waits_with_the_other() {
    let mut r = Rig::new(false).await;
    let volume = VolumeAsked {
        volume: true,
        muted: false,
    };
    let mute = VolumeAsked {
        volume: false,
        muted: true,
    };
    r.output.set_output_volume(1.0, true, mute);
    r.flush().await;
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    assert!(r.calls("SetVolume", "DesiredVolume").is_empty());
    r.output.set_output_volume(0.2, false, volume);
    r.flush().await;
    assert_eq!(r.calls("SetVolume", "DesiredVolume"), ["20"]);
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1"]);
    // Before the first is sent, the latest of each is kept.
    r.output.set_output_volume(0.4, true, volume);
    r.output.set_output_volume(0.4, false, mute);
    r.output.set_output_volume(0.5, false, volume);
    r.flush().await;
    assert_eq!(r.calls("SetVolume", "DesiredVolume"), ["20", "50"]);
    assert_eq!(r.calls("SetMute", "DesiredMute"), ["1", "0"]);
}

#[tokio::test]
async fn a_device_with_no_mute_to_report_says_its_volume() {
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().info.remove("CurrentMute");
    let device = Device {
        volume: Some(30),
        muted: None,
        ..r.mock.device().await
    };
    let said = [Event::RemoteVolume {
        volume: 0.3,
        muted: false,
    }];
    r.devices
        .send_replace(Devices::from([(device.player_id, device)]));
    (r.output, r.actor) = UpnpBackend::prepare_actor(
        r.output.id,
        r.devices.subscribe(),
        r.output.listener,
        StreamTokens::default(),
        Timing::default(),
    )
    .unwrap();
    // At first as it was probed, and then as it was polled.
    assert_eq!(r.output.drain(), said);
    r.poll(0).await;
    assert_eq!(r.output.drain(), said);
}

#[tokio::test]
async fn verify_respects_open_cancel() {
    let mut r = Rig::new(false).await;
    let cancel = Arc::new(ritornel_playback::OpenCancel::default());
    r.output.set_open_cancel(Arc::clone(&cancel));
    let _guard = cancel.begin_cancel();
    let err = r
        .output
        .load(&r.audio, r.facts, &r.meta, 0, 1)
        .expect_err("cancelled open must abort file verification");
    assert_eq!(err.reason, "cancelled");
}

#[tokio::test]
async fn verify_in_flight_waits_for_slot_and_honors_cancel() {
    let mut r = Rig::new(false).await;
    let cancel = Arc::new(ritornel_playback::OpenCancel::default());
    r.output.set_open_cancel(Arc::clone(&cancel));
    // Simulate a wedged prior verification holding the single in-flight slot.
    let holder_cancel = Arc::new(ritornel_playback::OpenCancel::default());
    let holder_scope = holder_cancel.enter().unwrap();
    let _held = ritornel_playback::OpenGate::acquire(
        &r.output.verify_gate,
        &holder_cancel,
        &holder_scope,
        std::time::Instant::now() + Duration::from_secs(1),
        "busy",
    )
    .unwrap();
    let cancel_bg = Arc::clone(&cancel);
    let stopper = std::thread::spawn(move || {
        while !cancel_bg.is_opening() {
            std::thread::yield_now();
        }
        cancel_bg.begin_cancel();
    });
    let err = r
        .output
        .load(&r.audio, r.facts, &r.meta, 0, 1)
        .expect_err("waiting on wedged verify slot must abort promptly on cancel");
    stopper.join().unwrap();
    assert_eq!(err.reason, "cancelled");
}

#[tokio::test]
async fn earlier_rejected_seek_does_not_defeat_settling_for_newer_seek() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.drain();

    // Queue two seeks before the actor executes the first SOAP request.
    r.output.seek(1, 10_000, 2).unwrap();
    r.output.seek(2, 30_000, 3).unwrap();

    // Reject only the first seek, then accept the second.
    let first = r.actor.commands.try_recv().unwrap();
    let second = r.actor.commands.try_recv().unwrap();
    r.mock.firmware.lock().unwrap().faults.insert("Seek".into());
    r.actor.control(first).await;
    r.mock.firmware.lock().unwrap().faults.remove("Seek");
    r.actor.control(second).await;
    r.output.drain();

    // A stale 0s sample followed by arrival at 31s must stay inside settling
    // and produce no spurious RemoteSeek events.
    r.mock.set("RelTime", "00:00:00");
    r.poll(500).await;
    r.mock.set("RelTime", "00:00:31");
    r.poll(1000).await;
    let events = r.output.drain();
    assert!(
        !events.iter().any(|e| matches!(e, Event::RemoteSeek { .. })),
        "unexpected RemoteSeek after superseded seek failure: {events:?}"
    );
}

struct PlayerRig {
    _scratch: crate::testing::Scratch,
    _devices: watch::Sender<Devices>,
    tokens: StreamTokens,
    server: ritornel_engine::ServerStore,
    library: ritornel_engine::LibraryStore,
    mock: Mock,
    actor: Actor,
    player: ritornel_playback::Player,
    first_track_id: ritornel_contract::Id,
    second_track_id: ritornel_contract::Id,
    track_ids: Vec<ritornel_contract::Id>,
    mono: Arc<std::sync::atomic::AtomicI64>,
    clock: Instant,
}

fn write_silent_wav(path: &Path, seconds: u32, fill: u8) {
    let sample_rate: u32 = 8_000;
    let data_len = sample_rate * seconds;
    let mut buf = Vec::with_capacity(44 + data_len as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes()); // byte rate (8-bit mono)
    buf.extend_from_slice(&1u16.to_le_bytes()); // block align
    buf.extend_from_slice(&8u16.to_le_bytes()); // bits per sample
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.resize(44 + data_len as usize, fill);
    std::fs::write(path, buf).unwrap();
}

impl PlayerRig {
    async fn new_tracks(seconds: u32) -> Self {
        Self::new_tracks_with_durations(&[seconds, seconds]).await
    }

    async fn new_tracks_with_durations(durations: &[u32]) -> Self {
        use crate::testing::SetClock;
        use ritornel_contract::Id;
        use ritornel_engine::{
            Command, Fingerprint, JobState, LibraryStore, NewJob, OsEntropy, ScanSettings,
            ServerStore, WriteRequest, run_scan,
        };
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Player, PlayerSetup, Timekeeper,
        };
        use std::sync::atomic::{AtomicI64, Ordering};

        #[derive(Debug)]
        struct FakeTime(Arc<AtomicI64>);
        impl Timekeeper for FakeTime {
            fn mono_ms(&self) -> i64 {
                self.0.load(Ordering::Relaxed)
            }
            fn boot(&self) -> Option<Id> {
                Some(Id::from_bytes([7; 16]))
            }
            fn zone(&self) -> Option<String> {
                None
            }
        }

        let scratch = crate::testing::Scratch::new();
        let music = scratch.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        for (idx, &seconds) in durations.iter().enumerate() {
            let name = format!("{:02}-track.wav", idx + 1);
            write_silent_wav(&music.join(name), seconds, 0x80 + idx as u8);
        }

        let clock: Arc<dyn ritornel_engine::Clock> = Arc::new(SetClock::at(1_794_776_400_000));
        let entropy: Arc<dyn ritornel_engine::Entropy> = Arc::new(OsEntropy);
        let server = ServerStore::open_in_memory(Arc::clone(&clock), Arc::clone(&entropy)).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create(
            &scratch.path().join("library.db"),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::clone(&clock),
            Arc::clone(&entropy),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        server.add_root("Music", music.to_str().unwrap()).unwrap();
        library
            .add_source(
                WriteRequest {
                    method: "sources.add",
                    command: Some(Command {
                        id: Id::from_bytes([0xd1; 16]),
                        fingerprint: Fingerprint::of("sources.add", &[1]),
                    }),
                    client: None,
                },
                "Music",
                |source, _| source.public_id.to_string(),
            )
            .unwrap();
        let source = library.sources().unwrap().into_iter().next().unwrap();
        server
            .start_job(
                Command {
                    id: Id::from_bytes([0xd2; 16]),
                    fingerprint: Fingerprint::of("library.scan", &[1]),
                },
                "library.scan",
                NewJob {
                    kind: "scan",
                    dedupe_key: source.name,
                    target_kind: "source",
                    target: source.public_id,
                    params_json: "{}".to_owned(),
                    session: None,
                },
            )
            .unwrap();
        let job = server
            .claim_job(Id::from_bytes([0xd3; 16]))
            .unwrap()
            .unwrap();
        let row = job.id;
        run_scan(job, &server, &library, ScanSettings::default()).unwrap();
        server.finish_job(row, JobState::Succeeded, None).unwrap();
        let listed = library.list_tracks(&Default::default()).unwrap().items;
        assert_eq!(listed.len(), durations.len());
        let mut track_ids = Vec::with_capacity(listed.len());
        for (item, &seconds) in listed.iter().zip(durations.iter()) {
            assert_eq!(item.duration_ms, Some(i64::from(seconds) * 1_000));
            track_ids.push(Id::from(item.track_id));
        }
        let first_track_id = track_ids[0];
        let second_track_id = track_ids[1];

        let mock = Mock::new().await;
        let device = mock.device().await;
        let player_id = device.player_id;
        let (devices, snapshot) = watch::channel(Devices::from([(player_id, device)]));
        let tokens = StreamTokens::default();
        let (output, actor) = UpnpBackend::prepare_actor(
            player_id,
            snapshot,
            "127.0.0.1:4747".parse().unwrap(),
            tokens.clone(),
            Timing::default(),
        )
        .unwrap();
        let mono = Arc::new(AtomicI64::new(1_000));
        let setup = PlayerSetup {
            server_id: identity.server_id,
            player_id,
            device: None,
            platform: None,
            run: Id::from_bytes([3; 16]),
            clock,
            timekeeper: Arc::new(FakeTime(Arc::clone(&mono))),
            entropy,
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
        };
        let (player, _) =
            Player::restore(setup, Box::new(output), &server, Some(library.store())).unwrap();
        Self {
            _scratch: scratch,
            _devices: devices,
            tokens,
            server,
            library,
            mock,
            actor,
            player,
            first_track_id,
            second_track_id,
            track_ids,
            mono,
            clock: Instant::now(),
        }
    }

    async fn flush(&mut self) {
        while let Ok(cmd) = self.actor.commands.try_recv() {
            self.actor.control(cmd).await;
        }
    }

    async fn poll(&mut self, ms: u64) {
        self.clock += Duration::from_millis(ms);
        self.actor.poll(|| self.clock).await;
    }

    fn current_uri(&self) -> String {
        lock(&self.actor.shared)
            .loaded()
            .unwrap()
            .current
            .uri
            .clone()
    }

    fn live(&self, uri: &str) -> bool {
        self.tokens
            .lookup(uri.rsplit('/').nth(1).unwrap())
            .is_some()
    }

    fn calls(&self, action: &str) -> usize {
        self.mock
            .firmware
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == action)
            .count()
    }

    fn soap_calls(&self) -> Vec<String> {
        self.mock
            .firmware
            .lock()
            .unwrap()
            .calls
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn req(n: u8, method: &'static str) -> ritornel_playback::Request {
        use ritornel_contract::Id;
        use ritornel_engine::{Command, Fingerprint};
        ritornel_playback::Request {
            command: Command {
                id: Id::from_bytes([n; 16]),
                fingerprint: Fingerprint::of(method, &[n]),
            },
            method,
            answer: Box::new(|_| String::new()),
        }
    }

    fn play_tracks(&mut self, cmd_byte: u8, tracks: Vec<ritornel_contract::Id>) {
        use ritornel_playback::{ContextKind, PlayTracks};

        self.player
            .play(
                Self::req(cmd_byte, "playback.play"),
                PlayTracks {
                    tracks,
                    start: Some(0),
                    context: (ContextKind::Manual, None),
                    actor: None,
                    shuffle: None,
                    known: true,
                },
                &self.server,
                Some(self.library.store()),
            )
            .unwrap();
    }

    fn pause(&mut self, cmd_byte: u8) {
        self.player
            .pause(Self::req(cmd_byte, "playback.pause"), &self.server)
            .unwrap();
    }

    fn resume(&mut self, cmd_byte: u8) {
        self.player
            .resume(
                Self::req(cmd_byte, "playback.resume"),
                &self.server,
                Some(self.library.store()),
            )
            .unwrap();
    }

    fn seek(&mut self, cmd_byte: u8, position_ms: i64) {
        let entry = self.player.state().current.as_ref().unwrap().entry_id;
        self.player
            .seek(
                Self::req(cmd_byte, "playback.seek"),
                entry,
                position_ms,
                &self.server,
                Some(self.library.store()),
            )
            .unwrap();
    }
}

#[tokio::test]
async fn idle_close_releases_state_and_leases_without_sending_stop() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let first = r.uri();
    let second = r.queue().await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5_000).await;
    r.mock.firmware.lock().unwrap().calls.clear();

    assert!(r.output.close());
    r.flush().await;

    assert!(r.mock.firmware.lock().unwrap().calls.is_empty());
    assert!(!r.live(&first));
    assert!(!r.live(&second));
    assert!(matches!(lock(&r.output.shared).phase, TrackPhase::Idle));
    assert!(r.output.lost().is_none());
}

#[tokio::test]
async fn idle_close_after_takeover_preserves_fault_and_sends_nothing() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5_000).await;
    r.mock.set("PlayMedium", "SPOTIFY");
    r.poll(5_000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    r.mock.firmware.lock().unwrap().calls.clear();

    assert!(!r.output.close());
    r.flush().await;
    assert!(r.mock.firmware.lock().unwrap().calls.is_empty());
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
}

#[tokio::test]
async fn player_idle_close_while_paused_sends_no_soap() {
    use ritornel_playback::{CLOSE_OUTPUT_AFTER_MS, Status};
    use std::sync::atomic::Ordering;

    let mut rig = PlayerRig::new_tracks(300).await;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");
    let first = rig.first_track_id;
    rig.play_tracks(1, vec![first]);
    rig.flush().await;
    let uri = rig.current_uri();
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();

    rig.pause(2);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    rig.poll(5_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert!(rig.live(&uri));
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mono
        .fetch_add(CLOSE_OUTPUT_AFTER_MS + 1_000, Ordering::Relaxed);
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.soap_calls().is_empty());
    assert!(!rig.live(&uri));
    assert!(matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle));
    assert_eq!(rig.player.state().status, Status::Paused);
    assert!(rig.player.state().output_failing.is_none());
}

#[tokio::test]
async fn takeover_while_playing_with_reltime_equal_duration_does_not_advance() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(10, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:08");
    rig.poll(8_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    // AirPlay takeover shape: STOPPED on our URI, THIRD-DLNA, RelTime == TrackDuration.
    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.set("SpotifyActive", "1");
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("SetNextAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn takeover_while_paused_with_reltime_equal_duration_is_takeover() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(12, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:08");
    rig.poll(8_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();

    rig.pause(13);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    rig.poll(5_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.poll(5_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn rejected_seek_near_end_followed_by_stopped_is_takeover() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(20, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:08");
    rig.poll(8_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("Seek".into());
    rig.seek(21, 299_000);
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("SetNextAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn accepted_seek_near_end_with_only_stopped_is_takeover_after_settle() {
    let mut rig = PlayerRig::new_tracks(300).await;
    // Generous settle window keeps the inside-vs-after boundary immune to runner load.
    lock(&rig.actor.shared).timing.seek_settle = Duration::from_secs(60);
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(30, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:08");
    rig.poll(8_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.seek(31, 295_000);
    rig.flush().await;
    rig.clock = Instant::now();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    // Still inside the settle window: tolerated, no fault and no advance.
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert!(rig.player.state().output_failing.is_none());

    // Once the settle window closes without a confirming PLAYING sample: TakenOver.
    rig.poll(60_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("SetNextAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );

    // Confirming PLAYING at 4:55 after the seek DOES allow a real natural end to drain.
    let mut rig = PlayerRig::new_tracks(300).await;
    lock(&rig.actor.shared).timing.seek_settle = Duration::from_secs(60);
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(32, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:08");
    rig.poll(8_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.seek(33, 295_000);
    rig.flush().await;
    rig.clock = Instant::now();
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.mock.set("RelTime", "00:04:55");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(4_000).await;
    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:05:00");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.player.state().output_failing.is_none());
    assert_ne!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn repeated_stopped_samples_never_accrue_elapsed_time_into_drain() {
    // Even with a confirmed PLAYING position at 4:50 inside a settle window,
    // repeated STOPPED polls freeze elapsed time and fault TakenOver once settling ends.
    let mut r = Rig::new(false).await;
    r.meta.duration_ms = Some(300_000);
    r.mock.set("TrackDuration", "00:05:00");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:04:50");
    r.poll(290_000).await;
    let settle_until = r.clock + Duration::from_secs(20);
    {
        let mut s = lock(&r.output.shared);
        let session = s.loaded_mut().unwrap();
        session.stage = LoadedStage::Active {
            playing: true,
            clock: PlaybackClock::Settling {
                until: settle_until,
                from_rel: Some(290_000),
            },
        };
    }

    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("RelTime", "00:05:00");
    for _ in 0..19 {
        r.poll(1_000).await;
        assert!(r.output.lost().is_none());
    }
    r.poll(2_000).await;

    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    assert!(r.output.drain().iter().all(|e| !matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
}

#[tokio::test]
async fn pause_interval_does_not_accrue_eof_elapsed_time() {
    for (poll_while_paused, reltime_on_resume) in [(true, true), (true, false), (false, false)] {
        let mut r = Rig::new(false).await;
        r.meta.duration_ms = Some(300_000);
        r.mock.set("TrackDuration", "00:05:00");
        r.load(0).await;
        r.playing().await;
        r.mock.set("RelTime", "00:04:45");
        r.poll(285_000).await;
        r.output.drain();

        r.output.pause();
        r.flush().await;
        if poll_while_paused {
            r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
            r.poll(5_000).await;
            r.poll(15_000).await;
        } else {
            r.clock += Duration::from_secs(20);
        }

        r.output.play();
        r.flush().await;
        r.mock.set("CurrentTransportState", "PLAYING");
        if reltime_on_resume {
            r.mock.set("RelTime", "00:04:45");
        } else {
            r.mock.set("RelTime", "NOT_IMPLEMENTED");
        }
        r.poll(1_000).await;

        r.mock.set("CurrentTransportState", "STOPPED");
        r.mock.set("RelTime", "00:05:00");
        r.poll(1_000).await;

        assert_eq!(
            r.output.lost().unwrap().fault.unwrap().reason,
            OutputProblemReason::TakenOver,
            "poll_while_paused={poll_while_paused}, reltime_on_resume={reltime_on_resume}"
        );
        assert!(r.output.drain().iter().all(|e| !matches!(
            e,
            Event::Ended {
                end: End::Drained,
                ..
            }
        )));
    }
}

#[tokio::test]
async fn polls_without_reltime_do_not_advance_eof_clock() {
    let mut r = Rig::new(false).await;
    r.meta.duration_ms = Some(300_000);
    r.mock.set("TrackDuration", "00:05:00");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:04:50");
    r.poll(290_000).await;
    r.output.drain();

    // 15 PLAYING polls carrying no usable RelTime must not accrue 15 s of elapsed time.
    r.mock.set("RelTime", "NOT_IMPLEMENTED");
    for _ in 0..15 {
        r.poll(1_000).await;
        assert!(r.output.lost().is_none());
    }

    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("RelTime", "00:05:00");
    r.poll(1_000).await;

    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    assert!(r.output.drain().iter().all(|e| !matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
}

#[tokio::test]
async fn eof_duration_uses_larger_of_catalogue_and_speaker() {
    // 1. Catalogue shorter (30 s) than speaker TrackDuration (5:00), takeover at 35 s:
    //    must fault TakenOver, send nothing, and stay on entry 1.
    let mut rig = PlayerRig::new_tracks(30).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(40, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:35");
    rig.poll(35_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );

    // 2. Catalogue longer (60 s) than real audio (50 s) by more than EOF_MARGIN_MS:
    //    real end at 50 s reads as TakenOver (pinned known fail-closed limit).
    let mut r = Rig::new(false).await;
    r.mock.set("TrackDuration", "00:00:50");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:50");
    r.poll(50_000).await;
    r.output.drain();
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(1_000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );

    // 3. No catalogue duration (None or Some(0)): speaker TrackDuration governs.
    for cat_duration in [None, Some(0)] {
        let mut r = Rig::new(false).await;
        r.meta.duration_ms = cat_duration;
        r.mock.set("TrackDuration", "00:01:00");
        r.load(0).await;
        r.playing().await;
        r.mock.set("RelTime", "00:00:10");
        r.poll(10_000).await;
        r.mock.set("CurrentTransportState", "STOPPED");
        r.mock.set("RelTime", "00:01:00");
        r.poll(1_000).await;
        assert_eq!(
            r.output.lost().unwrap().fault.unwrap().reason,
            OutputProblemReason::TakenOver,
            "early stop with cat_duration={cat_duration:?}"
        );

        let mut r = Rig::new(false).await;
        r.meta.duration_ms = cat_duration;
        r.mock.set("TrackDuration", "00:01:00");
        r.load(0).await;
        r.playing().await;
        r.mock.set("RelTime", "00:00:59");
        r.poll(59_000).await;
        r.output.drain();
        r.mock.set("CurrentTransportState", "STOPPED");
        r.mock.set("RelTime", "00:01:00");
        r.poll(1_000).await;
        assert!(r.output.lost().is_none(), "cat_duration={cat_duration:?}");
        assert!(r.output.drain().iter().any(|e| matches!(
            e,
            Event::Ended {
                end: End::Drained,
                ..
            }
        )));
    }

    // 4. Zero speaker TrackDuration: catalogue duration governs.
    let mut r = Rig::new(false).await;
    r.mock.set("TrackDuration", "00:00:00");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:59");
    r.poll(59_000).await;
    r.output.drain();
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(1_000).await;
    assert!(r.output.lost().is_none());
    assert!(r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
}

#[tokio::test]
async fn taken_over_session_sends_no_soap_on_idle_close_quit_or_drop() {
    use ritornel_playback::CLOSE_OUTPUT_AFTER_MS;
    use std::sync::atomic::Ordering;

    for deliver_tick_first in [false, true] {
        let mut rig = PlayerRig::new_tracks(300).await;
        let first = rig.first_track_id;
        rig.mock.set("TrackDuration", "00:05:00");
        rig.mock.set("RelTime", "00:00:00");

        rig.play_tracks(50, vec![first]);
        rig.flush().await;
        rig.mock.set("CurrentTransportState", "PLAYING");
        rig.poll(1_000).await;
        rig.mock.set("RelTime", "00:00:08");
        rig.poll(8_000).await;
        rig.player
            .tick(&rig.server, Some(rig.library.store()))
            .unwrap();

        rig.mock.set("CurrentTransportState", "STOPPED");
        rig.mock.set("RelTime", "00:05:00");
        rig.poll(1_000).await;
        if deliver_tick_first {
            rig.player
                .tick(&rig.server, Some(rig.library.store()))
                .unwrap();
            assert_eq!(
                rig.player.state().output_failing.unwrap().reason,
                Some(OutputProblemReason::TakenOver)
            );
        }
        rig.mock.firmware.lock().unwrap().calls.clear();

        // Idle close tick sends nothing.
        rig.mono
            .fetch_add(CLOSE_OUTPUT_AFTER_MS + 1_000, Ordering::Relaxed);
        rig.player
            .tick(&rig.server, Some(rig.library.store()))
            .unwrap();
        rig.flush().await;
        assert!(
            rig.soap_calls().is_empty(),
            "idle close sent SOAP after takeover (deliver_tick_first={deliver_tick_first})"
        );

        // Quit (shutdown) sends nothing.
        rig.player.shutdown(&rig.server).unwrap();
        rig.flush().await;
        assert!(
            rig.soap_calls().is_empty(),
            "shutdown sent SOAP after takeover (deliver_tick_first={deliver_tick_first})"
        );

        // Drop sends nothing.
        let PlayerRig {
            player,
            mut actor,
            mock,
            ..
        } = rig;
        drop(player);
        while let Ok(cmd) = actor.commands.try_recv() {
            actor.control(cmd).await;
        }
        assert!(
            mock.firmware.lock().unwrap().calls.is_empty(),
            "drop sent SOAP after takeover (deliver_tick_first={deliver_tick_first})"
        );
    }
}

#[tokio::test]
async fn real_natural_end_with_next_entry_drains_and_loads_next() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(60, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(299_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:05:00");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.player.state().output_failing.is_none());
    assert_ne!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
    assert_eq!(rig.calls("SetAVTransportURI"), 1);
    assert_eq!(rig.calls("Play"), 1);
}

#[tokio::test]
async fn real_natural_end_with_nothing_queued_drains_and_stops() {
    use ritornel_playback::Status;

    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(62, vec![first]);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(299_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:05:00");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(rig.player.state().status, Status::Stopped);
    assert!(rig.player.state().output_failing.is_none());
    assert!(matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle));
}

#[tokio::test]
async fn gapless_join_between_five_minute_tracks_and_load_window_stopped() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.set("CurrentTransportState", "STOPPED");

    rig.play_tracks(70, vec![first, second]);
    rig.flush().await;
    rig.clock = Instant::now();
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    // Load window: STOPPED with RelTime == TrackDuration for 1 s is not a takeover.
    rig.poll(500).await;
    rig.poll(500).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert!(rig.player.state().output_failing.is_none());

    // Speaker enters PLAYING and advertises entry 2 as next URI.
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.mock.set("RelTime", "00:00:00");
    rig.poll(500).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.poll(1_000).await;
    let next_uri = rig.mock.firmware.lock().unwrap().next.clone();
    assert!(!next_uri.is_empty());

    rig.mock.set("RelTime", "00:04:59");
    rig.poll(298_000).await;

    // Gapless join to entry 2 without reporting STOPPED, carrying trailing RelTime.
    rig.mock.set("TrackURI", &next_uri);
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert!(rig.player.state().output_failing.is_none());
    let entry2_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry2_id, entry1_id);

    // Early takeover on entry 2 must fault TakenOver rather than draining on entry 1's RelTime.
    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:05:00");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert_eq!(
        rig.player.state().output_failing.unwrap().reason,
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry2_id
    );
}

#[tokio::test]
async fn gapless_join_without_confirmed_position_does_not_drain_on_stopped() {
    // 1. Join a 2 s track with PLAYING and RelTime=NOT_IMPLEMENTED, then STOPPED 1 s later:
    //    must report TakenOver and never load entry 3.
    let mut rig = PlayerRig::new_tracks_with_durations(&[300, 2, 300]).await;
    let ids = rig.track_ids.clone();
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(72, ids);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.poll(1_000).await;
    let entry2_uri = rig.mock.firmware.lock().unwrap().next.clone();
    assert!(!entry2_uri.is_empty());

    rig.mock.set("RelTime", "00:04:59");
    rig.poll(298_000).await;

    rig.mock.set("TrackURI", &entry2_uri);
    rig.mock.set("TrackDuration", "00:00:02");
    rig.mock.set("RelTime", "NOT_IMPLEMENTED");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    let entry2_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry2_id, entry1_id);
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:00:02");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(
        rig.player.state().output_failing.unwrap().reason,
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry2_id
    );

    // 2. Join a 5 s track carrying entry 1's trailing RelTime (discarded by CarryOver),
    //    then STOPPED 3.1 s later: must report TakenOver and never load entry 3.
    let mut rig = PlayerRig::new_tracks_with_durations(&[300, 5, 300]).await;
    let ids = rig.track_ids.clone();
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(74, ids);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.poll(1_000).await;
    let entry2_uri = rig.mock.firmware.lock().unwrap().next.clone();
    assert!(!entry2_uri.is_empty());

    rig.mock.set("RelTime", "00:04:59");
    rig.poll(298_000).await;

    rig.mock.set("TrackURI", &entry2_uri);
    rig.mock.set("TrackDuration", "00:00:05");
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    let entry2_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry2_id, entry1_id);
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:00:05");
    rig.poll(3_100).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(
        rig.player.state().output_failing.unwrap().reason,
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry2_id
    );
}

#[tokio::test]
async fn gapless_join_with_confirmed_positions_drains_and_advances() {
    let mut rig = PlayerRig::new_tracks_with_durations(&[300, 5, 300]).await;
    let ids = rig.track_ids.clone();
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(76, ids);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.poll(1_000).await;
    let entry2_uri = rig.mock.firmware.lock().unwrap().next.clone();
    assert!(!entry2_uri.is_empty());

    rig.mock.set("RelTime", "00:04:59");
    rig.poll(298_000).await;

    // Gapless join to entry 2, followed by confirmed PLAYING positions on entry 2.
    rig.mock.set("TrackURI", &entry2_uri);
    rig.mock.set("TrackDuration", "00:00:05");
    rig.mock.set("RelTime", "00:00:01");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    let entry2_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry2_id, entry1_id);

    rig.mock.set("RelTime", "00:00:04");
    rig.poll(3_000).await;
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:00:05");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.player.state().output_failing.is_none());
    let entry3_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry3_id, entry1_id);
    assert_ne!(entry3_id, entry2_id);
    assert_eq!(rig.calls("SetAVTransportURI"), 1);
    assert_eq!(rig.calls("Play"), 1);
}

#[tokio::test]
async fn backward_seek_from_near_end_followed_by_stopped_is_takeover() {
    let mut rig = PlayerRig::new_tracks(300).await;
    lock(&rig.actor.shared).timing.seek_settle = Duration::from_secs(60);
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(80, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:04:59");
    rig.poll(299_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.seek(81, 8_000);
    rig.flush().await;
    rig.clock = Instant::now();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    // Still inside settle window: tolerated.
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert!(rig.player.state().output_failing.is_none());

    // After settle window expires without a confirming PLAYING sample: TakenOver.
    rig.poll(60_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(
        rig.player.state().output_failing.unwrap().reason,
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn pause_without_polls_then_resume_and_immediate_stopped_is_takeover() {
    let mut rig = PlayerRig::new_tracks(300).await;
    let first = rig.first_track_id;
    let second = rig.second_track_id;
    rig.mock.set("TrackDuration", "00:05:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(84, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:04:45");
    rig.poll(285_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    // Pause, wait 20 s with zero polls, resume, then receive STOPPED before any PLAYING poll.
    rig.pause(85);
    rig.flush().await;
    rig.clock += Duration::from_secs(20);
    rig.resume(86);
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:05:00");
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(
        rig.player.state().output_failing.unwrap().reason,
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(rig.calls("SetAVTransportURI"), 0);
    assert_eq!(rig.calls("Play"), 0);
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(
        rig.player.state().current.as_ref().unwrap().entry_id,
        entry1_id
    );
}

#[tokio::test]
async fn startup_pause_detects_confirmed_takeover_without_sending_stop() {
    for (state, medium, uri, expected_source) in [
        ("PLAYING", "THIRD-DLNA", "http://127.0.0.1/other.flac", None),
        (
            "PAUSED_PLAYBACK",
            "THIRD-DLNA",
            "http://127.0.0.1/other.flac",
            None,
        ),
        ("PLAYING", "AIRPLAY", "wiimu_airplay", Some("AirPlay")),
        (
            "PAUSED_PLAYBACK",
            "SPOTIFY",
            "spotify:track:123",
            Some("Spotify"),
        ),
    ] {
        let mut r = Rig::new(false).await;
        r.output.load(&r.audio, r.facts, &r.meta, 0, 1).unwrap();
        r.output.play();
        r.output.pause();
        r.flush().await;
        let ours = r.uri();
        assert!(
            r.output
                .queue_next(&r.audio, r.facts, &r.meta, 2)
                .unwrap()
                .is_some()
        );
        r.flush().await;
        let next_uri = lock(&r.output.shared)
            .loaded()
            .unwrap()
            .next
            .as_ref()
            .unwrap()
            .track
            .uri
            .clone();
        // Queued next track is not published until playback begins.
        assert!(!r.live(&next_uri));

        // Stale stopped / transitioning samples during startup pause must be tolerated.
        for (stale_state, stale_medium, stale_uri) in [
            ("STOPPED", "THIRD-DLNA", ours.as_str()),
            ("STOPPED", "THIRD-DLNA", "http://127.0.0.1/previous.flac"),
            ("NO_MEDIA_PRESENT", "THIRD-DLNA", ""),
            ("TRANSITIONING", "THIRD-DLNA", ""),
            ("STOPPED", "SPOTIFY", "spotify:track:stale"),
        ] {
            r.mock.set("CurrentTransportState", stale_state);
            r.mock.set("PlayMedium", stale_medium);
            r.mock.set("TrackURI", stale_uri);
            r.poll(5000).await;
            assert!(
                r.output.lost().is_none(),
                "stale sample ({stale_state}, {stale_medium}, {stale_uri}) faulted unexpectedly"
            );
            assert!(r.live(&ours));
        }

        // A confirmed takeover on another source must release control and end the queued span.
        r.mock.set("CurrentTransportState", state);
        r.mock.set("PlayMedium", medium);
        r.mock.set("TrackURI", uri);
        r.poll(5000).await;

        let fault = r
            .output
            .lost()
            .unwrap_or_else(|| panic!("takeover ({state}, {medium}, {uri}) was ignored"))
            .fault
            .unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), expected_source);
        assert!(!r.live(&ours));
        assert!(!r.live(&next_uri));
        assert!(matches!(
            r.output.drain().as_slice(),
            [Event::Ended {
                span: 2,
                end: End::Replaced,
                ..
            }]
        ));

        // Idle close preserves the unreported fault; unload after takeover sends no Stop.
        assert!(!r.output.close());
        r.output.unload();
        r.flush().await;
        assert!(
            r.calls("Stop", "InstanceID").is_empty(),
            "Stop sent after takeover ({state}, {medium}, {uri})"
        );
    }
}

#[tokio::test]
async fn startup_pause_during_track_switch_tolerates_stale_own_uri() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let track_a_uri = r.uri();

    // Switch to track B and pause before the first matching PLAYING sample.
    r.output.load(&r.audio, r.facts, &r.meta, 0, 2).unwrap();
    r.output.play();
    r.output.pause();
    r.flush().await;
    let track_b_uri = r.uri();
    assert_ne!(track_a_uri, track_b_uri);

    // A stale GetPositionInfo still reporting track A's stream URL alongside
    // PAUSED_PLAYBACK or PLAYING must not trigger a false TakenOver.
    for state in ["PAUSED_PLAYBACK", "PLAYING"] {
        r.mock.set("CurrentTransportState", state);
        r.mock.set("TrackURI", &track_a_uri);
        r.poll(1000).await;
        assert!(
            r.output.lost().is_none(),
            "stale own URI during track switch faulted under {state}"
        );
        assert!(r.live(&track_b_uri));
    }

    // Once track B actually starts, playback proceeds normally.
    r.mock.set("TrackURI", &track_b_uri);
    r.playing().await;
    assert!(r.output.lost().is_none());
    assert!(
        r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::Began { span: 2, .. }))
    );

    // A known external source (AirPlay or Spotify) taking over during paused
    // startup must still fault even when TrackURI still holds our old own URI.
    for (medium, expected_source) in [("AIRPLAY", "AirPlay"), ("SPOTIFY", "Spotify")] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        let old_uri = r.uri();

        r.output.load(&r.audio, r.facts, &r.meta, 0, 2).unwrap();
        r.output.play();
        r.output.pause();
        r.flush().await;
        let new_uri = r.uri();
        assert_ne!(old_uri, new_uri);

        r.mock.set("CurrentTransportState", "PLAYING");
        r.mock.set("PlayMedium", medium);
        r.mock.set("TrackURI", &old_uri);
        r.poll(1000).await;

        let fault = r
            .output
            .lost()
            .unwrap_or_else(|| {
                panic!("takeover ({medium}) with stale own URI during track switch was ignored")
            })
            .fault
            .unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), Some(expected_source));
        assert!(!r.live(&new_uri));
        assert!(!r.output.close());
        r.output.unload();
        r.flush().await;
        assert!(
            r.calls("Stop", "InstanceID").is_empty(),
            "Stop sent after {medium} takeover with stale own URI"
        );
    }
}

#[tokio::test]
async fn paused_previous_seek_and_relocate_tolerate_own_uri_and_catch_takeover() {
    // 1. Paused seek onto the previous track (URI-only reload, activated=false, deadline=None).
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let first_uri = r.uri();
    let second_uri = r.queue().await;
    r.mock.set("TrackURI", &second_uri);
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;

    r.output.seek(1, 5000, 3).unwrap();
    r.flush().await;
    let reloaded_uri = r.uri();
    assert_ne!(reloaded_uri, first_uri);
    assert_ne!(reloaded_uri, second_uri);

    // Stale URI from the previous own span is tolerated.
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.mock.set("TrackURI", &second_uri);
    r.poll(5000).await;
    assert!(r.output.lost().is_none());
    assert!(r.live(&reloaded_uri));

    // A genuine foreign source is detected and idle close sends no Stop.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("TrackURI", "http://127.0.0.1/foreign.flac");
    r.poll(5000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    assert!(!r.live(&reloaded_uri));
    assert!(!r.output.close());
    r.output.unload();
    r.flush().await;
    assert!(r.calls("Stop", "InstanceID").is_empty());

    // 2. Paused relocate (old URI may have a different endpoint IP).
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    let pre_relocate_uri = r.uri();
    let actions = lock(&r.output.shared)
        .relocate(
            &r.output.tokens,
            "127.0.0.2:4747".parse().unwrap(),
            "127.0.0.2".parse().unwrap(),
        )
        .unwrap();
    assert_eq!(actions.len(), 1);
    let post_relocate_uri = lock(&r.output.shared).loaded().unwrap().current.uri.clone();
    assert_ne!(pre_relocate_uri, post_relocate_uri);

    // Pre-relocate URI on the old endpoint is tolerated via `last_uri`.
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.mock.set("TrackURI", &pre_relocate_uri);
    r.poll(5000).await;
    assert!(r.output.lost().is_none());

    // A foreign source is still detected and idle close sends no Stop.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock
        .set("TrackURI", "http://127.0.0.1/other-controller.flac");
    r.poll(5000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    assert!(!r.output.close());
    r.output.unload();
    r.flush().await;
    assert!(r.calls("Stop", "InstanceID").is_empty());
}

#[tokio::test]
async fn startup_pause_after_play_and_remote_pause_detect_takeover_without_stop() {
    for remote_pause in [false, true] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        let ours = r.uri();
        if remote_pause {
            r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
            r.poll(1000).await;
            assert!(r.output.lost().is_none());
        } else {
            r.output.pause();
            r.flush().await;
        }

        r.mock.set("CurrentTransportState", "PLAYING");
        r.mock.set("TrackURI", "http://127.0.0.1/foreign.flac");
        r.poll(5000).await;

        let fault = r.output.lost().unwrap().fault.unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert!(!r.live(&ours));

        assert!(!r.output.close());
        r.output.unload();
        r.flush().await;
        assert!(r.calls("Stop", "InstanceID").is_empty());

        // Taking control back later stops the competing source before loading.
        r.mock.firmware.lock().unwrap().calls.clear();
        r.load(0).await;
        let calls: Vec<_> = r
            .mock
            .firmware
            .lock()
            .unwrap()
            .calls
            .iter()
            .map(|(action, _)| action.clone())
            .collect();
        assert_eq!(calls, ["Stop", "SetAVTransportURI", "Play"]);
    }
}

#[tokio::test]
async fn refused_startup_pause_retries_when_playing_and_stays_paused() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(1)
    );

    // Stay paused and do not burn retries while the speaker is still transitioning.
    for _ in 0..5 {
        r.poll(1000).await;
        assert!(r.output.drain().is_empty());
        assert!(r.output.lost().is_none());
    }
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // Speaker finishes buffering and begins playing past control_settle: retry Pause.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert_eq!(
        r.mock.firmware.lock().unwrap().info["CurrentTransportState"],
        "PAUSED_PLAYBACK"
    );
    assert!(r.output.drain().is_empty());
    assert!(r.calls("SetNextAVTransportURI", "NextURI").is_empty());
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );

    // Subsequent PAUSED_PLAYBACK poll stays paused and sends no extra Pause.
    r.poll(5000).await;
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused
    )));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
}

#[tokio::test]
async fn unanswered_startup_pause_retries_when_playing_and_stays_paused() {
    use crate::external::mock::StartupPauseMode;

    // Waits on a real 50 ms socket timeout (under the test runner's one-minute
    // backstop) for the unanswered Pause; `flush_at_clock` stamps the retry
    // window on `r.clock`.
    let timing = Timing {
        control_timeout: Duration::from_millis(50),
        ..Timing::default()
    };
    let mut r = Rig::with_timing(false, timing).await;
    r.mock.firmware.lock().unwrap().startup_pause =
        StartupPauseMode::IgnoreWithoutReplyUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.clock = Instant::now();
    r.flush_at_clock().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(1)
    );

    // Speaker starts playing several seconds later after the unanswered Pause timed out.
    r.poll(2000).await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(3000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert_eq!(
        r.mock.firmware.lock().unwrap().info["CurrentTransportState"],
        "PAUSED_PLAYBACK"
    );
    assert!(r.output.drain().is_empty());
    assert!(r.output.lost().is_none());

    r.poll(5000).await;
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused
    )));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
}

#[tokio::test]
async fn device_resume_after_retried_startup_pause_is_followed() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;

    // Speaker begins playing and is paused by the retry.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(5000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert!(r.output.drain().is_empty());

    // Poll observes the confirmed PAUSED_PLAYBACK state.
    r.poll(5000).await;
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused
    )));

    // Genuine resume at the device must be followed immediately.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:02");
    r.poll(1000).await;
    let events = r.output.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. })),
        "expected Event::Began after device resume: {events:?}"
    );
    assert!(
        events.contains(&Event::RemoteResumed),
        "expected Event::RemoteResumed after device resume: {events:?}"
    );
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert_eq!(r.calls("SetNextAVTransportURI", "NextURI").len(), 1);
}

#[tokio::test]
async fn startup_pause_retries_are_bounded_and_reconcile_on_persistent_fault() {
    let mut r = Rig::new(false).await;
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("Pause".into());
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    for retry in 1..=3 {
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1 + retry);
        assert!(r.output.drain().is_empty());
    }

    // Retries are exhausted: keep 1s polling until the next poll reconciles to PLAYING.
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(1)
    );
    r.poll(5000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 4);
    let events = r.output.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. })),
        "expected Event::Began once retries exhausted: {events:?}"
    );
    assert!(
        events.contains(&Event::RemoteResumed),
        "expected Event::RemoteResumed once retries exhausted: {events:?}"
    );
}

#[tokio::test]
async fn local_resume_clears_unmet_startup_pause() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(1000).await;
    let events = r.output.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. }))
    );
    assert!(!events.contains(&Event::RemoteResumed));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
}

#[tokio::test]
async fn unmet_startup_pause_expires_after_buffering_window() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.output.pause();
    r.clock = Instant::now();
    r.flush_at_clock().await;
    // Still armed 1 ms before the buffering window expires on the test clock.
    r.poll(29_999).await;
    assert!(r.output.lost().is_none());
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(1)
    );
    // Expires exactly at the 30 s buffering window boundary.
    r.poll(1).await;
    assert!(r.output.lost().is_none());
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );
    r.playing().await;
    let events = r.output.drain();
    assert!(events.contains(&Event::RemoteResumed));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
}

#[tokio::test]
async fn observed_paused_state_clears_unmet_startup_pause() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused
    )));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(1000).await;
    assert!(r.output.drain().contains(&Event::RemoteResumed));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
}

#[tokio::test]
async fn superseded_failed_startup_pause_does_not_arm_retry() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");

    // Queue pause -> play -> pause before the actor sends the first Pause.
    r.output.pause();
    r.output.play();
    r.output.pause();

    let first_pause = r.actor.commands.try_recv().unwrap();
    let play = r.actor.commands.try_recv().unwrap();
    let second_pause = r.actor.commands.try_recv().unwrap();

    // First Pause fails, then the speaker accepts Play and the newer Pause.
    r.actor.control(first_pause).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::Accept;
    r.actor.control(play).await;
    r.actor.control(second_pause).await;

    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(5000).await;
    assert!(r.output.drain().contains(&Event::RemoteResumed));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
}

#[tokio::test]
async fn accepted_early_pause_with_slow_paused_ack_does_not_resend_pause() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    // Pause accepted while speaker still reports STOPPED; acknowledgement takes ~5s.
    r.mock.set("CurrentTransportState", "STOPPED");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert_eq!(
        lock(&r.output.shared).poll_interval(),
        Duration::from_secs(5)
    );

    for (state, step_ms) in [
        ("STOPPED", 1000),
        ("TRANSITIONING", 1500),
        ("TRANSITIONING", 1500),
        ("STOPPED", 1000),
    ] {
        r.mock.set("CurrentTransportState", state);
        r.poll(step_ms).await;
        assert!(r.output.lost().is_none());
        assert!(r.output.drain().is_empty());
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    }

    // Eventual PAUSED_PLAYBACK is accepted cleanly without extra Pause or events.
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    assert!(r.output.lost().is_none());
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused
    )));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // A later genuine resume at the speaker is still followed.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(1000).await;
    let events = r.output.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. }))
    );
    assert!(events.contains(&Event::RemoteResumed));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
}

#[tokio::test]
async fn takeover_with_position_at_duration_while_pause_retry_armed_faults_without_drain_or_soap() {
    use crate::external::mock::StartupPauseMode;

    for (state, medium, foreign_uri, expected_source) in [
        (
            "PLAYING",
            "THIRD-DLNA",
            Some("http://127.0.0.1/other.flac"),
            None,
        ),
        ("PAUSED_PLAYBACK", "SPOTIFY", None, Some("Spotify")),
        ("PLAYING", "AIRPLAY", Some("wiimu_airplay"), Some("AirPlay")),
    ] {
        let mut r = Rig::new(false).await;
        r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
        r.load(0).await;
        let ours = r.uri();
        r.mock.set("CurrentTransportState", "TRANSITIONING");
        r.mock.set("TrackDuration", "00:01:00");
        r.output.pause();
        r.flush().await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
        assert_eq!(
            lock(&r.output.shared).poll_interval(),
            Duration::from_secs(1)
        );

        // A STOPPED sample on our URI with RelTime == TrackDuration during an armed
        // startup pause retry must match PR 999's Starting classification: tolerated,
        // never drained, and sends no additional SOAP.
        r.mock.set("CurrentTransportState", "STOPPED");
        r.mock.set("RelTime", "00:01:00");
        r.mock.set("TrackDuration", "00:01:00");
        r.poll(1000).await;
        assert!(r.output.lost().is_none());
        assert!(r.output.drain().is_empty());
        assert!(r.live(&ours));
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
        assert!(r.calls("Stop", "InstanceID").is_empty());

        // Now a takeover report arrives with RelTime == TrackDuration (including a known
        // external source leaving our stale URI in TrackURI): it must fault as TakenOver,
        // never drain, and send no Pause or Stop on close() or unload().
        r.mock.set("CurrentTransportState", state);
        r.mock.set("PlayMedium", medium);
        if let Some(uri) = foreign_uri {
            r.mock.set("TrackURI", uri);
        }
        r.mock.set("RelTime", "00:01:00");
        r.mock.set("TrackDuration", "00:01:00");
        r.poll(1000).await;

        let fault = r
            .output
            .lost()
            .unwrap_or_else(|| panic!("expected TakenOver for ({state}, {medium})"))
            .fault
            .unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), expected_source);
        assert!(
            !r.output.drain().iter().any(|e| matches!(
                e,
                Event::Ended {
                    end: End::Drained,
                    ..
                }
            )),
            "takeover at position == duration must not drain"
        );
        assert!(!r.live(&ours));
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
        assert!(!r.output.close());
        r.output.unload();
        r.flush().await;
        assert!(r.calls("Stop", "InstanceID").is_empty());
    }
}

#[tokio::test]
async fn startup_pause_then_resume_drains_at_real_natural_end() {
    use crate::external::mock::StartupPauseMode;

    // 1. Refused startup pause -> retried Pause succeeds -> local resume -> real natural end.
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("TrackDuration", "00:01:00");
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // Speaker starts playing; retry pauses it without emitting Began or seeding eof_clock.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert!(r.output.drain().is_empty());
    assert!(
        lock(&r.output.shared)
            .loaded()
            .unwrap()
            .current
            .eof_clock
            .is_none()
    );

    // Settled paused; wait 20 s to ensure paused time never accrues toward EOF.
    r.poll(20_000).await;
    assert!(r.output.lost().is_none());
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Began { .. } | Event::RemoteResumed | Event::RemotePaused | Event::Ended { .. }
    )));

    // Local resume: first PLAYING sample transitions Starting -> Active and seeds eof_clock.
    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert!(
        r.output
            .drain()
            .iter()
            .any(|e| matches!(e, Event::Began { span: 1, .. }))
    );
    assert!(
        lock(&r.output.shared)
            .loaded()
            .unwrap()
            .current
            .eof_clock
            .is_some()
    );

    // Advance to the real end of the 60 s track and report STOPPED.
    r.mock.set("RelTime", "00:00:59");
    r.poll(58_000).await;
    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("RelTime", "00:01:00");
    r.poll(1000).await;
    assert!(r.output.lost().is_none());
    assert!(r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            span: 1,
            end: End::Drained,
            ..
        }
    )));

    // 2. After the same startup pause + resume, an early mid-track STOPPED with
    // RelTime == TrackDuration is still caught as TakenOver rather than drained.
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("TrackDuration", "00:01:00");
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    r.poll(5000).await;

    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:05");
    r.poll(1000).await;
    let _ = r.output.drain();

    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("RelTime", "00:01:00");
    r.poll(1000).await;
    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::TakenOver);
    assert!(!r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
}

#[tokio::test]
async fn idle_close_while_paused_during_startup_sends_nothing() {
    use crate::external::mock::StartupPauseMode;

    for mode in [
        StartupPauseMode::Accept,
        StartupPauseMode::RefuseUntilPlaying,
    ] {
        let mut r = Rig::new(false).await;
        r.mock.firmware.lock().unwrap().startup_pause = mode;
        r.load(0).await;
        let ours = r.uri();
        r.mock.set("CurrentTransportState", "TRANSITIONING");
        r.output.pause();
        r.flush().await;

        r.mock.firmware.lock().unwrap().calls.clear();
        assert!(r.output.close());
        r.flush().await;
        assert!(!r.live(&ours));
        assert!(
            r.mock.firmware.lock().unwrap().calls.is_empty(),
            "idle close during startup pause ({mode:?}) sent SOAP"
        );

        // Even if the speaker subsequently reports PLAYING on the old URI,
        // the closed session sends neither Pause nor Stop.
        r.mock.set("CurrentTransportState", "PLAYING");
        r.mock.set("RelTime", "00:00:02");
        r.poll(1000).await;
        assert!(
            r.calls("Pause", "InstanceID").is_empty(),
            "idle-closed startup pause ({mode:?}) retried Pause"
        );
        assert!(
            r.calls("Stop", "InstanceID").is_empty(),
            "idle-closed startup pause ({mode:?}) sent Stop"
        );
    }
}

#[tokio::test]
async fn retried_startup_pause_skips_unrecognised_medium_and_retries_on_dlna() {
    use crate::external::mock::StartupPauseMode;

    for dlna_medium in ["THIRD-DLNA", "third_dlna"] {
        let mut r = Rig::new(false).await;
        r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
        r.load(0).await;
        r.mock.set("CurrentTransportState", "TRANSITIONING");
        r.output.pause();
        r.flush().await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

        // Repro (a): PLAYING with our stale URI and an unrecognised medium must
        // neither send Pause nor spend a retry, while observation does not fault.
        r.mock.set("CurrentTransportState", "PLAYING");
        r.mock.set("PlayMedium", "SONGLIST-NETWORK");
        r.mock.set("RelTime", "00:00:01");
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
        assert!(r.output.lost().is_none());
        assert_eq!(
            lock(&r.output.shared).poll_interval(),
            Duration::from_secs(1)
        );

        // Positive DLNA evidence (THIRD-DLNA / third_dlna) allows the retry.
        r.mock.set("PlayMedium", dlna_medium);
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
        assert_eq!(
            r.mock.firmware.lock().unwrap().info["CurrentTransportState"],
            "PAUSED_PLAYBACK"
        );
        assert!(r.output.lost().is_none());
    }
}

#[tokio::test]
async fn retried_startup_pause_skips_when_extended_read_faults_and_keeps_retry_budget() {
    use crate::external::mock::StartupPauseMode;

    // 1. Repro (b): GetInfoEx answered earlier in the session, then AirPlay takes
    // over with our stale URI while GetInfoEx faults (standard fallback has no
    // PlayMedium). No Pause is sent; once GetInfoEx recovers with AIRPLAY, it faults.
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    // Extended read succeeds once in this session.
    r.poll(1000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // AirPlay takes over with our stale URI while GetInfoEx faults.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("PlayMedium", "AIRPLAY");
    r.mock.set("RelTime", "00:00:01");
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("GetInfoEx".into());
    r.poll(1000).await;
    assert_eq!(
        r.calls("Pause", "InstanceID").len(),
        1,
        "retried Pause must not be sent on standard fallback after extended read"
    );
    assert!(r.output.lost().is_none());

    // Once GetInfoEx recovers, AirPlay is caught as TakenOver with no Pause or Stop.
    r.mock.firmware.lock().unwrap().faults.remove("GetInfoEx");
    r.poll(1000).await;
    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::TakenOver);
    assert_eq!(fault.source.as_deref(), Some("AirPlay"));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // 2. Failed extended reads do not consume any of the 3 retry attempts.
    let mut r = Rig::new(false).await;
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("Pause".into());
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    r.poll(1000).await;

    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("GetInfoEx".into());
    for _ in 0..4 {
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    }

    // Re-enabling GetInfoEx with THIRD-DLNA still has all 3 retries available.
    r.mock.firmware.lock().unwrap().faults.remove("GetInfoEx");
    for retry in 1..=3 {
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1 + retry);
    }
    // Fourth poll reconciles to PLAYING without sending a 5th Pause.
    r.poll(5000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 4);
    assert!(r.output.drain().contains(&Event::RemoteResumed));
}

#[tokio::test]
async fn standard_renderer_reads_ownership_after_volume_before_retrying_pause() {
    use crate::external::mock::{PlayGate, StartupPauseMode};

    // 1. Repro (c): on a standard renderer, source switches to a foreign URI while
    // GetVolume is held. Because GetVolume/GetMute run before GetTransportInfo and
    // GetPositionInfo, the hub sees the foreign URI and sends no Pause.
    let mut r = Rig::new(false).await;
    {
        let mut f = r.mock.firmware.lock().unwrap();
        f.standard = true;
        f.startup_pause = StartupPauseMode::RefuseUntilPlaying;
    }
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    let gate = Arc::new(PlayGate::default());
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.mock.firmware.lock().unwrap().volume_gate = Some(gate.clone());

    let poll_time = r.clock + Duration::from_secs(1);
    let mut actor = r.actor;
    let poll_task = tokio::spawn(async move {
        actor.poll(|| poll_time).await;
        actor
    });

    gate.entered.notified().await;
    // Switch the speaker to a foreign URI while GetVolume is held.
    r.mock.set("TrackURI", "http://127.0.0.1/foreign.flac");
    r.mock.firmware.lock().unwrap().volume_gate = None;
    gate.release.notify_one();

    r.actor = poll_task.await.unwrap();
    r.clock = poll_time;

    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::TakenOver);
    assert_eq!(
        r.calls("Pause", "InstanceID").len(),
        1,
        "Pause must not be sent after source changed during GetVolume"
    );

    // 2. Standard renderer still playing our URI retries Pause cleanly.
    let mut r = Rig::new(false).await;
    {
        let mut f = r.mock.firmware.lock().unwrap();
        f.standard = true;
        f.startup_pause = StartupPauseMode::RefuseUntilPlaying;
    }
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
    assert_eq!(
        r.mock.firmware.lock().unwrap().info["CurrentTransportState"],
        "PAUSED_PLAYBACK"
    );
    assert!(r.output.lost().is_none());
}

#[tokio::test]
async fn standard_renderer_detects_takeover_when_volume_read_times_out() {
    use crate::external::mock::{PlayGate, StartupPauseMode};

    let mut r = Rig::new(false).await;
    {
        let mut f = r.mock.firmware.lock().unwrap();
        f.standard = true;
        f.startup_pause = StartupPauseMode::RefuseUntilPlaying;
    }
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    // Hold GetVolume until it hits its HTTP timeout while another source owns
    // the speaker. Transport/position must still be read and detect takeover.
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("TrackURI", "http://127.0.0.1/foreign.flac");
    r.mock.set("RelTime", "00:00:01");
    r.mock.firmware.lock().unwrap().volume_gate = Some(Arc::new(PlayGate::default()));
    r.poll(1000).await;

    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::TakenOver);
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert!(!r.output.close());
    r.output.unload();
    r.flush().await;
    assert!(r.calls("Stop", "InstanceID").is_empty());
}

#[tokio::test]
async fn standard_renderer_updates_position_and_mute_when_volume_read_fails() {
    use crate::external::mock::PlayGate;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().standard = true;
    r.load(0).await;
    r.playing().await;
    r.output.drain();

    // 1. GetVolume SOAP fault still updates position and mute.
    r.mock
        .firmware
        .lock()
        .unwrap()
        .faults
        .insert("GetVolume".into());
    r.mock.set("RelTime", "00:00:08");
    r.mock.set("CurrentMute", "1");
    r.poll(8000).await;
    assert!(r.output.lost().is_none());
    assert_eq!(
        lock(&r.output.shared).loaded().unwrap().current.position,
        8000
    );
    assert_eq!(r.output.progress().played, Played::Millis(8000));
    assert_eq!(
        r.output.drain(),
        [Event::RemoteVolume {
            volume: 0.3,
            muted: true,
        }]
    );

    // 2. GetVolume timeout (Error::Unreachable) still updates position and mute.
    {
        let mut f = r.mock.firmware.lock().unwrap();
        f.faults.remove("GetVolume");
        f.volume_gate = Some(Arc::new(PlayGate::default()));
    }
    r.mock.set("RelTime", "00:00:15");
    r.mock.set("CurrentMute", "0");
    r.poll(7000).await;
    assert!(r.output.lost().is_none());
    assert_eq!(
        lock(&r.output.shared).loaded().unwrap().current.position,
        15000
    );
    assert_eq!(r.output.progress().played, Played::Millis(15000));
    assert_eq!(
        r.output.drain(),
        [Event::RemoteVolume {
            volume: 0.3,
            muted: false,
        }]
    );
}

#[tokio::test]
async fn startup_recovers_when_play_response_is_lost_over_http() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let current_uri = Arc::new(Mutex::new(String::new()));
    let dropped_plays = Arc::new(AtomicUsize::new(0));
    let uri_slot = Arc::clone(&current_uri);
    let plays_slot = Arc::clone(&dropped_plays);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let uri_slot = Arc::clone(&uri_slot);
            let plays_slot = Arc::clone(&plays_slot);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req_body =
                    String::from_utf8_lossy(&buf[header_end..header_end + content_length]);
                let action = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("soapaction")
                            .then(|| v.trim().trim_matches('"'))
                    })
                    .unwrap_or("");
                if action.ends_with("#Play") {
                    // Simulate a speaker that accepts Play and drops the HTTP reply.
                    plays_slot.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                let resp_body = if action.ends_with("#SetAVTransportURI") {
                    let tag = "<CurrentURI>";
                    let start = req_body.find(tag).unwrap() + tag.len();
                    let end = req_body.find("</CurrentURI>").unwrap();
                    *uri_slot.lock().unwrap() = req_body[start..end].to_owned();
                    concat!(
                        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">"#,
                        r#"<s:Body><u:SetAVTransportURIResponse "#,
                        r#"xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/>"#,
                        r#"</s:Body></s:Envelope>"#,
                    )
                    .to_owned()
                } else {
                    let uri = uri_slot.lock().unwrap().clone();
                    format!(
                        concat!(
                            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">"#,
                            r#"<s:Body><u:GetInfoExResponse "#,
                            r#"xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">"#,
                            r#"<CurrentTransportState>PLAYING</CurrentTransportState>"#,
                            r#"<TrackURI>{uri}</TrackURI><RelTime>00:00:00</RelTime>"#,
                            r#"<TrackDuration>00:01:00</TrackDuration>"#,
                            r#"<PlayMedium>THIRD-DLNA</PlayMedium>"#,
                            r#"</u:GetInfoExResponse></s:Body></s:Envelope>"#,
                        ),
                        uri = uri,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nCONTENT-LENGTH: {}\r\n\
                     CONTENT-TYPE: text/xml; charset=\"utf-8\"\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let base = url::Url::parse(&format!("http://{addr}/description.xml")).unwrap();
    let desc = upnp::Description {
        friendly_name: "Studio".into(),
        manufacturer: "Linkplay".into(),
        model_name: "Tabletop".into(),
        model_description: "Linkplay".into(),
        udn: "uuid:TEST-PLAY-DROP".into(),
        description_url: base.clone(),
        renderer_ip: addr.ip(),
        av_transport_url: base.join("/upnp/av").unwrap(),
        rendering_control_url: base.join("/upnp/rc").unwrap(),
        connection_manager_url: None,
    };
    let id = upnp::external_player_id(&desc.udn);
    let device = Device {
        player_id: id,
        control: Upnp::new(desc),
        fixed_volume: false,
        external_source: None,
        volume: None,
        muted: None,
        reachable: true,
        since_ms: 0,
    };
    let (_tx, snapshot) = watch::channel(Devices::from([(id, device)]));
    let (mut output, mut actor) = UpnpBackend::prepare_actor(
        id,
        snapshot,
        "127.0.0.1:4747".parse().unwrap(),
        StreamTokens::default(),
        Timing::default(),
    )
    .unwrap();
    let audio = tempfile::Builder::new()
        .suffix(".flac")
        .tempfile()
        .unwrap()
        .into_temp_path();
    std::fs::write(&audio, b"media").unwrap();
    let facts = FileFacts::of(&std::fs::metadata(&audio).unwrap());
    let meta = TrackMeta {
        title: Some("Signal".into()),
        artist: Some("The Paper Dial".into()),
        album: Some("Glass Minutes".into()),
        mime: Some("audio/flac".into()),
        duration_ms: Some(60000),
        size_bytes: facts.size_bytes,
        sample_rate_hz: Some(44100),
        bit_depth: Some(24),
        channels: Some(2),
        art_id: None,
    };

    output.load(&audio, facts, &meta, 0, 1).unwrap();
    output.play();
    let clock = Instant::now();
    while let Ok(cmd) = actor.commands.try_recv() {
        actor.control_at(cmd, || clock).await;
    }

    assert_eq!(dropped_plays.load(Ordering::SeqCst), 1);
    let uri = current_uri.lock().unwrap().clone();
    assert!(output.lost().is_none());
    assert!(
        output
            .tokens
            .lookup(uri.rsplit('/').nth(1).unwrap())
            .is_some()
    );

    actor.poll(|| clock).await;
    server.abort();
    assert!(output.lost().is_none());
    assert!(
        output
            .drain()
            .iter()
            .any(|event| matches!(event, Event::Began { span: 1, .. }))
    );
}
