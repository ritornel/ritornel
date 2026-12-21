use super::state::SampleVerdict;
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
            Timing {
                guard_retry: Duration::ZERO,
                ..Timing::default()
            },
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
        assert_eq!(r.output.progress().played, Played::Millis(3000));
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
    r.mock.set("CurrentTransportState", "PLAYING");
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
    r.mock.set("CurrentTransportState", "PLAYING");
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
async fn observe_denylist_and_sdk_media_take_over_while_unrecognised_media_can_drain() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    // Unrecognised PlayMedium never ends a playing session while URI is ours.
    for medium in ["", "THIRD-DLNA", "NETWORK", "Future firmware value"] {
        r.mock.set("PlayMedium", medium);
        r.poll(1000).await;
        assert!(r.output.lost().is_none(), "medium {medium:?} faulted");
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
    // Vendor SDK PlayMedium values (Linkplay2020/wiim src/wiim/consts.py) fault
    // TakenOver even if TrackURI still holds a stale URI.
    for (medium, name) in [
        ("SONGLIST-NETWORK", "Network"),
        ("SONGLIST-LOCAL", "Local"),
        ("SONGLIST-LOCAL_TF", "Local"),
        ("RADIO-NETWORK", "Radio"),
        ("QPLAY", "QPlay"),
        ("Samba", "Samba"),
        ("PHONO", "Phono"),
        ("AUXIN", "Line In"),
        ("RCA", "RCA"),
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
        assert_eq!(info.external_source().as_deref(), Some(name), "{medium}");
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.mock.set("PlayMedium", medium);
        r.poll(1000).await;
        let fault = r
            .output
            .lost()
            .unwrap_or_else(|| panic!("SDK medium {medium:?} did not fault TakenOver"))
            .fault
            .unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), Some(name));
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
async fn drain_resets_phase_to_idle_and_revokes_grants() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    let first = r.uri();
    r.playing().await;
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    r.flush().await;
    let second = lock(&r.output.shared)
        .loaded()
        .unwrap()
        .next
        .as_ref()
        .unwrap()
        .track
        .uri
        .clone();
    assert!(r.live(&first) && r.live(&second));

    r.mock.set("RelTime", "00:00:58");
    r.poll(58_000).await;
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(2_000).await;

    assert!(!r.live(&first) && !r.live(&second));
    let events = r.output.drain();
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Ended {
            span: 1,
            end: End::Drained,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Ended {
            span: 2,
            end: End::Replaced,
            ..
        }
    )));
    let state = lock(&r.output.shared);
    assert!(matches!(state.phase, TrackPhase::Idle));
    assert!(state.lost().is_none());
    assert_eq!(state.poll_interval(), state.timing.poll * 5);
}

#[tokio::test]
async fn fault_revokes_grants_and_keeps_progress_until_unload() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    let first = r.uri();
    r.playing().await;
    r.mock.set("RelTime", "00:00:02");
    r.poll(2000).await;
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    r.flush().await;
    let second = lock(&r.output.shared)
        .loaded()
        .unwrap()
        .next
        .as_ref()
        .unwrap()
        .track
        .uri
        .clone();
    r.output.drain();

    r.mock.set("PlayMedium", "SPOTIFY");
    r.poll(1000).await;
    assert!(!r.live(&first) && !r.live(&second));
    assert!(matches!(
        lock(&r.output.shared).phase,
        TrackPhase::Faulted { .. }
    ));
    let progress = r.output.progress();
    assert_eq!(progress.span, 1);
    assert_eq!(progress.played, Played::Millis(2000));
    assert!(progress.lost.is_some());

    r.output.unload();
    r.flush().await;
    assert!(matches!(lock(&r.output.shared).phase, TrackPhase::Idle));
    assert!(r.output.drain().iter().any(|e| matches!(
        e,
        Event::Ended {
            span: 1,
            end: End::Replaced,
            ..
        }
    )));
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

        // Idle close after takeover preserves the fault for Player::tick and sends no Stop.
        assert!(!r.output.close());
        assert!(r.output.lost().is_some());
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
    assert!(r.output.lost().is_some());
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
    assert!(r.output.lost().is_some());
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
        assert!(r.output.lost().is_some());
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

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause =
        StartupPauseMode::IgnoreWithoutReplyUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    r.clock = Instant::now();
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
async fn takeover_during_unmet_startup_pause_faults_without_pause_or_stop() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("PlayMedium", "SPOTIFY");
    r.mock.set("TrackURI", "spotify:track:123");
    r.poll(1000).await;
    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::TakenOver);
    assert_eq!(fault.source.as_deref(), Some("Spotify"));
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);
    assert!(!r.output.close());
    assert!(r.output.lost().is_some());
    r.flush().await;
    assert!(r.calls("Stop", "InstanceID").is_empty());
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
    r.flush().await;
    r.poll(31000).await;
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

/// Rule 1 + original real-speaker incident: after startup pause settles and
/// another source takes over between polls, idle close sends no UPnP command of
/// any kind and revokes the stream lease.
#[tokio::test]
async fn rule1_idle_close_after_startup_pause_takeover_sends_nothing() {
    use crate::external::mock::StartupPauseMode;

    for (state, medium, uri) in [
        ("STOPPED", "THIRD-DLNA", ""),
        ("TRANSITIONING", "SPOTIFY", "spotify:track:999"),
        ("PLAYING", "Airplay", "airplay://session"),
        ("PLAYING", "THIRD-DLNA", "http://127.0.0.1/foreign.flac"),
    ] {
        let mut r = Rig::new(false).await;
        r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
        r.load(0).await;
        r.mock.set("CurrentTransportState", "TRANSITIONING");
        r.output.pause();
        r.flush().await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

        r.mock.set("CurrentTransportState", "PLAYING");
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 2);
        r.poll(5000).await;
        assert!(r.output.lost().is_none());
        let ours = r.uri();

        // Takeover lands between the last 5 s poll and the 30 s idle close.
        r.mock.set("CurrentTransportState", state);
        r.mock.set("PlayMedium", medium);
        if !uri.is_empty() {
            r.mock.set("TrackURI", uri);
        }
        r.mock.firmware.lock().unwrap().calls.clear();

        assert!(r.output.close());
        r.flush().await;

        assert!(
            r.mock.firmware.lock().unwrap().calls.is_empty(),
            "idle close sent SOAP after takeover ({state}, {medium}, {uri})"
        );
        assert!(!r.live(&ours));
    }
}

/// Rule 1: idle close on a speaker still paused on our own URI releases server
/// state and revokes its stream lease without sending Stop or probing the speaker.
#[tokio::test]
async fn rule1_idle_close_while_paused_on_our_uri_sends_nothing_and_revokes_lease() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5000).await;
    r.output.drain();
    let ours = r.uri();
    r.mock.firmware.lock().unwrap().calls.clear();

    assert!(r.output.close());
    r.flush().await;

    assert!(r.mock.firmware.lock().unwrap().calls.is_empty());
    assert!(!r.live(&ours));
    assert!(r.output.lost().is_none());
    assert!(matches!(
        r.output.drain().as_slice(),
        [Event::Ended {
            span: 1,
            end: End::Replaced,
            ..
        }]
    ));
}

/// Rule 1 + fault preservation: `close()` returns `false` on a faulted session
/// so a takeover observed between `take_in` and `close_if_idle` is never erased.
#[tokio::test]
async fn rule1_close_preserves_unreported_fault_for_tick() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("PlayMedium", "SPOTIFY");
    r.mock.set("TrackURI", "spotify:track:1");
    r.poll(1000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
    r.mock.firmware.lock().unwrap().calls.clear();

    assert!(!r.output.close());
    assert!(r.output.lost().is_some());
    assert!(r.mock.firmware.lock().unwrap().calls.is_empty());

    r.output.unload();
    assert!(r.output.close());
    r.flush().await;
    assert!(r.mock.firmware.lock().unwrap().calls.is_empty());
}

/// Rule 2: server-initiated Stop (`unload`/quit) and handoff Pause send only
/// when a fresh read confirms empty or `THIRD-DLNA` medium, no known external
/// source, our current or advertised next URI, and `PLAYING` or `TRANSITIONING`.
#[tokio::test]
async fn rule2_guarded_stop_and_pause_require_ours_and_playing_or_transitioning() {
    // 1. Positive cases: PLAYING and TRANSITIONING on "" or "THIRD-DLNA" with
    //    current or advertised next URI send both Stop and handoff Pause.
    for (medium, state, use_next) in [
        ("", "PLAYING", false),
        ("THIRD-DLNA", "PLAYING", false),
        ("THIRD-DLNA", "TRANSITIONING", false),
        ("", "TRANSITIONING", true),
        ("THIRD-DLNA", "PLAYING", true),
    ] {
        for pause in [false, true] {
            let mut r = Rig::new(false).await;
            r.load(0).await;
            r.playing().await;
            let uri = if use_next { r.queue().await } else { r.uri() };
            r.mock.set("PlayMedium", medium);
            r.mock.set("TrackURI", &uri);
            r.mock.set("CurrentTransportState", state);
            r.mock.firmware.lock().unwrap().calls.clear();

            if pause {
                r.output.pause_for_handoff();
            } else {
                r.output.unload();
            }
            r.flush().await;

            let expected = if pause { "Pause" } else { "Stop" };
            assert_eq!(
                r.calls(expected, "InstanceID").len(),
                1,
                "expected {expected} for ({medium:?}, {state}, next={use_next})"
            );
            assert!(r.output.lost().is_none());
        }
    }

    // 2. Negative cases: PAUSED_PLAYBACK, STOPPED, NO_MEDIA_PRESENT, unrecognised
    //    media (NETWORK, Future firmware value), SDK foreign media even with our
    //    stale URI, sticky Spotify with empty medium, or foreign URI send nothing.
    for (label, startup, medium, state, foreign_uri, spotify_active) in [
        (
            "paused_ours",
            false,
            "THIRD-DLNA",
            "PAUSED_PLAYBACK",
            false,
            false,
        ),
        ("stopped_ours", false, "THIRD-DLNA", "STOPPED", false, false),
        (
            "no_media_ours",
            false,
            "THIRD-DLNA",
            "NO_MEDIA_PRESENT",
            false,
            false,
        ),
        (
            "unrecognised_network",
            false,
            "NETWORK",
            "PLAYING",
            false,
            false,
        ),
        (
            "unrecognised_future",
            false,
            "Future firmware value",
            "PLAYING",
            false,
            false,
        ),
        (
            "songlist_stale_uri",
            false,
            "SONGLIST-NETWORK",
            "PLAYING",
            false,
            false,
        ),
        (
            "spotify_stale_uri",
            false,
            "SPOTIFY",
            "PLAYING",
            false,
            true,
        ),
        (
            "airplay_stale_uri",
            false,
            "AIRPLAY",
            "PLAYING",
            false,
            false,
        ),
        ("auxin_stale_uri", false, "AUXIN", "PLAYING", false, false),
        ("phono_stale_uri", false, "PHONO", "PLAYING", false, false),
        (
            "sticky_spotify_empty_medium",
            false,
            "",
            "PLAYING",
            false,
            true,
        ),
        (
            "foreign_uri_active",
            false,
            "THIRD-DLNA",
            "PLAYING",
            true,
            false,
        ),
        (
            "foreign_uri_unconfirmed_startup",
            true,
            "THIRD-DLNA",
            "PLAYING",
            true,
            false,
        ),
        (
            "foreign_medium_unconfirmed_startup",
            true,
            "SPOTIFY",
            "TRANSITIONING",
            false,
            true,
        ),
    ] {
        for pause in [false, true] {
            let mut r = Rig::new(false).await;
            r.load(0).await;
            if !startup {
                r.playing().await;
            }
            r.mock.set("PlayMedium", medium);
            r.mock.set("CurrentTransportState", state);
            r.mock
                .set("SpotifyActive", if spotify_active { "1" } else { "0" });
            if foreign_uri {
                r.mock.set("TrackURI", "http://127.0.0.1/foreign.flac");
            }
            r.mock.firmware.lock().unwrap().calls.clear();

            if pause {
                r.output.pause_for_handoff();
            } else {
                r.output.unload();
            }
            r.flush().await;

            assert!(
                r.calls("Stop", "InstanceID").is_empty(),
                "unexpected Stop for {label} (pause={pause})"
            );
            assert!(
                r.calls("Pause", "InstanceID").is_empty(),
                "unexpected Pause for {label} (pause={pause})"
            );
        }
    }
}

/// Rule 2: quit (`pause_for_shutdown` + `unload`) sends nothing when paused or
/// taken over, and sends Stop only when actively playing our URI.
#[tokio::test]
async fn rule2_quit_stops_only_when_playing_ours() {
    for (scenario, state, medium, uri, expected_stops) in [
        ("playing_ours", "PLAYING", "THIRD-DLNA", "", 1),
        ("transitioning_ours", "TRANSITIONING", "THIRD-DLNA", "", 1),
        ("paused_ours", "PAUSED_PLAYBACK", "THIRD-DLNA", "", 0),
        (
            "taken_over_spotify",
            "PLAYING",
            "SPOTIFY",
            "spotify:track:456",
            0,
        ),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.mock.set("CurrentTransportState", state);
        r.mock.set("PlayMedium", medium);
        if !uri.is_empty() {
            r.mock.set("TrackURI", uri);
        }
        r.mock.firmware.lock().unwrap().calls.clear();

        r.output.pause_for_shutdown();
        r.output.unload();
        r.flush().await;

        assert!(r.calls("Pause", "InstanceID").is_empty(), "{scenario}");
        assert_eq!(
            r.calls("Stop", "InstanceID").len(),
            expected_stops,
            "{scenario}"
        );
    }
}

/// Rule 2: paused locally, someone presses hardware Play before our next poll;
/// unload checks fresh, sees PLAYING on our URI, and sends Stop.
#[tokio::test]
async fn rule2_stop_sends_when_paused_locally_but_speaker_resumed_our_uri() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5000).await;

    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.firmware.lock().unwrap().calls.clear();
    r.output.unload();
    r.flush().await;

    assert_eq!(r.calls("Stop", "InstanceID").len(), 1);
    assert!(r.output.lost().is_none());
}

/// Rule 2: standard UPnP renderers without GetInfoEx check URI alone (skipping
/// volume/mute) and fall back to GetMediaInfo when TrackURI is NOT_IMPLEMENTED.
#[tokio::test]
async fn rule2_guarded_stop_on_standard_upnp_uses_uri_only_and_media_info_fallback() {
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().standard = true;
    r.load(0).await;
    r.playing().await;
    r.mock.firmware.lock().unwrap().calls.clear();

    r.output.unload();
    r.flush().await;

    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(
        calls,
        [
            "GetTransportInfo",
            "GetPositionInfo",
            "GetVolume",
            "GetMute",
            "Stop"
        ]
    );

    // Fallback to GetMediaInfo when TrackURI is NOT_IMPLEMENTED.
    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().standard = true;
    r.load(0).await;
    r.playing().await;
    let ours = r.uri();
    r.mock.set("CurrentURI", &ours);
    r.mock.set("TrackURI", "NOT_IMPLEMENTED");
    r.mock.firmware.lock().unwrap().calls.clear();

    r.output.unload();
    r.flush().await;

    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert_eq!(
        calls,
        [
            "GetTransportInfo",
            "GetPositionInfo",
            "GetMediaInfo",
            "GetVolume",
            "GetMute",
            "Stop"
        ]
    );
}

#[tokio::test]
async fn pause_for_shutdown_queues_nothing_on_upnp() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.firmware.lock().unwrap().calls.clear();

    r.output.pause_for_shutdown();

    assert!(
        r.actor.commands.try_recv().is_err(),
        "pause_for_shutdown must not queue any actor command on UPnP"
    );
    assert!(r.calls("Pause", "InstanceID").is_empty());
}

#[tokio::test]
async fn retried_startup_pause_leaving_buffering_device_stopped_is_not_a_takeover() {
    use crate::external::mock::StartupPauseMode;

    let mut r = Rig::new(false).await;
    r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.output.pause();
    r.flush().await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 1);

    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(1000).await;
    assert_eq!(r.calls("Pause", "InstanceID").len(), 2);

    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(5000).await;

    assert!(r.output.lost().is_none());
    assert!(!lock(&r.output.shared).was_taken_over);

    r.mock.firmware.lock().unwrap().calls.clear();
    r.output.load(&r.audio, r.facts, &r.meta, 0, 2).unwrap();
    r.flush().await;
    assert!(r.calls("Stop", "InstanceID").is_empty());
}

/// Third-review missing test: handoff Pause during startup clears the startup
/// deadline so a paused handoff does not fault `Unreachable` after 5 s.
#[tokio::test]
async fn handoff_pause_clears_startup_deadline() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "STOPPED");
    r.output.pause_for_handoff();
    r.flush().await;

    r.poll(40_000).await;
    assert!(r.output.lost().is_none());
}

/// Rule 3: failed, malformed, or unreachable probes retry once and then fail
/// closed (send nothing, report no takeover) for both Stop and handoff Pause.
#[tokio::test]
async fn rule3_guarded_stop_and_pause_fail_closed_on_fault_malformed_and_unreachable() {
    for mode in ["fault", "malformed", "unreachable"] {
        for pause in [false, true] {
            let mut r = Rig::new(false).await;
            r.load(0).await;
            r.playing().await;
            r.mock.firmware.lock().unwrap().calls.clear();

            if mode == "fault" {
                let mut f = r.mock.firmware.lock().unwrap();
                f.faults.insert("GetInfoEx".into());
                f.faults.insert("GetTransportInfo".into());
            } else if mode == "malformed" {
                r.mock.firmware.lock().unwrap().bad_info = true;
            }

            let firmware = Arc::clone(&r.mock.firmware);
            if mode == "unreachable" {
                let Rig {
                    mock,
                    devices: _devices,
                    mut output,
                    mut actor,
                    ..
                } = r;
                drop(mock);
                if pause {
                    output.pause_for_handoff();
                } else {
                    output.unload();
                }
                while let Ok(cmd) = actor.commands.try_recv() {
                    actor.control(cmd).await;
                }
                assert!(output.lost().is_none(), "{mode} pause={pause}");
                assert!(
                    !firmware
                        .lock()
                        .unwrap()
                        .calls
                        .iter()
                        .any(|(n, _)| n == "Stop" || n == "Pause"),
                    "{mode} pause={pause}"
                );
                continue;
            }

            if pause {
                r.output.pause_for_handoff();
            } else {
                r.output.unload();
            }
            r.flush().await;

            assert!(
                r.calls("Stop", "InstanceID").is_empty(),
                "{mode} pause={pause}"
            );
            assert!(
                r.calls("Pause", "InstanceID").is_empty(),
                "{mode} pause={pause}"
            );
            assert!(r.output.lost().is_none(), "{mode} pause={pause}");
            if mode == "malformed" {
                assert_eq!(
                    r.calls("GetInfoEx", "InstanceID").len(),
                    2,
                    "expected 1 initial probe + 1 retry for malformed ({pause})"
                );
            }
        }
    }
}

/// Rule 3: a transient first probe failure recovers on the single retry (sending
/// the command when playing ours), while two consecutive timeouts fail closed with
/// zero commands. Uses `Timing::guard_probe_timeout` without pausing tokio time.
#[tokio::test]
async fn rule3_guarded_probe_retries_once_then_succeeds_or_times_out_closed() {
    // 1. First GetInfoEx returns malformed XML, second succeeds with PLAYING -> sends command.
    for pause in [false, true] {
        let mut r = Rig::new(false).await;
        {
            let mut s = lock(&r.output.shared);
            s.timing.guard_probe_timeout = Duration::from_millis(80);
            s.timing.guard_retry = Duration::from_millis(10);
        }
        r.load(0).await;
        r.playing().await;
        r.mock.firmware.lock().unwrap().bad_info_remaining = 1;
        r.mock.firmware.lock().unwrap().calls.clear();

        if pause {
            r.output.pause_for_handoff();
        } else {
            r.output.unload();
        }
        r.flush().await;

        assert_eq!(r.calls("GetInfoEx", "InstanceID").len(), 2);
        let expected = if pause { "Pause" } else { "Stop" };
        assert_eq!(r.calls(expected, "InstanceID").len(), 1);
    }

    // 2. Both GetInfoEx calls hang until timeout -> fails closed, sends nothing.
    for pause in [false, true] {
        let mut r = Rig::new(false).await;
        {
            let mut s = lock(&r.output.shared);
            s.timing.guard_probe_timeout = Duration::from_millis(80);
            s.timing.guard_retry = Duration::from_millis(10);
        }
        r.load(0).await;
        r.playing().await;
        r.mock.firmware.lock().unwrap().ignore_info = true;
        r.mock.firmware.lock().unwrap().calls.clear();

        if pause {
            r.output.pause_for_handoff();
        } else {
            r.output.unload();
        }
        r.flush().await;

        assert_eq!(
            r.calls("GetInfoEx", "InstanceID").len(),
            2,
            "expected two probe attempts before timing out closed (pause={pause})"
        );
        assert!(r.calls("Stop", "InstanceID").is_empty());
        assert!(r.calls("Pause", "InstanceID").is_empty());
        assert!(r.output.lost().is_none());
    }
}

/// Rule 4 + third-review post-seek regression repro: `STOPPED`, `NO_MEDIA_PRESENT`,
/// and `TRANSITIONING` inside `SEEK_SETTLE` (3 s) on our medium and URI (or
/// momentarily empty URI) are never `TakenOver` or `Drained`.
#[tokio::test]
async fn rule4_post_seek_stopped_and_no_media_inside_settle_are_not_takeover_or_drain() {
    // 1. Inside SEEK_SETTLE (even near EOF), STOPPED/NO_MEDIA_PRESENT/TRANSITIONING
    //    with our URI or empty URI are transient and neither fault nor drain.
    for (state, empty_uri) in [
        ("STOPPED", false),
        ("NO_MEDIA_PRESENT", false),
        ("TRANSITIONING", false),
        ("STOPPED", true),
        ("NO_MEDIA_PRESENT", true),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        let ours = r.uri();
        // Seek near EOF (59 s of 60 s) so a naive eof_end check would falsely drain.
        r.output.seek(1, 59_000, 2).unwrap();
        r.flush().await;
        r.clock = Instant::now();
        r.output.drain();

        r.mock.set("CurrentTransportState", state);
        r.mock.set("TrackURI", if empty_uri { "" } else { &ours });
        r.mock.set("RelTime", "00:00:59");
        r.poll(1000).await;

        assert!(
            r.output.lost().is_none(),
            "post-seek ({state}, empty_uri={empty_uri}) faulted inside settle window"
        );
        assert!(
            r.output.drain().is_empty(),
            "post-seek ({state}, empty_uri={empty_uri}) falsely drained inside settle window"
        );
        assert!(r.live(&ours));
    }

    // 2. Foreign URI or non-DLNA medium during SEEK_SETTLE still faults TakenOver at once.
    for (medium, uri) in [
        ("SPOTIFY", "spotify:track:1"),
        ("THIRD-DLNA", "http://127.0.0.1/foreign.flac"),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.output.seek(1, 20_000, 2).unwrap();
        r.flush().await;
        r.clock = Instant::now();

        r.mock.set("CurrentTransportState", "STOPPED");
        r.mock.set("PlayMedium", medium);
        r.mock.set("TrackURI", uri);
        r.poll(1000).await;

        assert_eq!(
            r.output.lost().unwrap().fault.unwrap().reason,
            OutputProblemReason::TakenOver
        );
    }

    // 3. Once SEEK_SETTLE (3 s) expires, STOPPED mid-track reports TakenOver.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.seek(1, 20_000, 2).unwrap();
    r.flush().await;
    r.clock = Instant::now();

    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(1000).await;
    assert!(r.output.lost().is_none());
    r.poll(3000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
}

/// Rule 4: `STOPPED`, `NO_MEDIA_PRESENT`, `TRANSITIONING`, and an empty
/// `TrackURI` inside the post-pause settle window (`CONTROL_SETTLE`, 4 s)
/// before `PAUSED_PLAYBACK` arrives are transient, while foreign sources fault
/// at once and a later `STOPPED` after `PAUSED_PLAYBACK` faults.
#[tokio::test]
async fn rule4_post_pause_stopped_and_empty_uri_inside_control_settle_are_not_takeover() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let ours = r.uri();
    r.output.pause();
    r.flush().await;
    r.clock = Instant::now();

    for (state, empty_uri) in [
        ("STOPPED", false),
        ("NO_MEDIA_PRESENT", false),
        ("TRANSITIONING", false),
        ("STOPPED", true),
        ("PAUSED_PLAYBACK", true),
    ] {
        r.mock.set("CurrentTransportState", state);
        r.mock.set("TrackURI", if empty_uri { "" } else { &ours });
        r.poll(400).await;
        assert!(
            r.output.lost().is_none(),
            "post-pause ({state}, empty_uri={empty_uri}) faulted inside CONTROL_SETTLE"
        );
    }

    // Once PAUSED_PLAYBACK on our URI confirms the pause, a subsequent STOPPED faults at once.
    r.mock.set("TrackURI", &ours);
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(400).await;
    assert!(r.output.lost().is_none());

    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(500).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
}

/// Post-seek 701 pause retry: a Pause (explicit or handoff) sent shortly after
/// a seek while the speaker is TRANSITIONING and refuses Pause (UPnP 701) arms
/// pause retry and pauses cleanly once PLAYING arrives without RemoteResumed.
#[tokio::test]
async fn post_seek_refused_pause_retries_once_playing_without_remote_resumed() {
    use crate::external::mock::StartupPauseMode;

    for handoff in [false, true] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        r.output.seek(1, 20_000, 2).unwrap();
        r.flush().await;
        r.clock = Instant::now();
        r.output.drain();

        r.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
        r.mock.set("CurrentTransportState", "TRANSITIONING");
        r.mock.firmware.lock().unwrap().calls.clear();

        if handoff {
            r.output.pause_for_handoff();
        } else {
            r.output.pause();
        }
        r.flush().await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 1, "handoff={handoff}");
        assert_eq!(lock(&r.output.shared).poll_interval(), POLL_INTERVAL);

        // Speaker finishes seeking and enters PLAYING; poll retries Pause cleanly.
        r.mock.set("CurrentTransportState", "PLAYING");
        r.mock.set("RelTime", "00:00:20");
        r.poll(1000).await;
        assert_eq!(r.calls("Pause", "InstanceID").len(), 2, "handoff={handoff}");
        assert_eq!(
            r.mock
                .firmware
                .lock()
                .unwrap()
                .info
                .get("CurrentTransportState")
                .map(String::as_str),
            Some("PAUSED_PLAYBACK")
        );

        r.poll(5000).await;
        assert!(r.output.lost().is_none(), "handoff={handoff}");
        assert!(
            !r.output.drain().contains(&Event::RemoteResumed),
            "post-seek retried pause must not emit RemoteResumed (handoff={handoff})"
        );
    }
}

/// Pins existing `Actor::poll` serial guard: a poll already in flight when a
/// Seek is queued is discarded before classification.
#[tokio::test]
async fn poll_in_flight_racing_seek_is_discarded_by_serial() {
    use crate::external::mock::PlayGate;

    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;

    let gate = Arc::new(PlayGate::default());
    r.mock.firmware.lock().unwrap().info_gate = Some(Arc::clone(&gate));
    r.mock.set("CurrentTransportState", "STOPPED");

    let mut actor = r.actor;
    let poll_at = r.clock + Duration::from_secs(1);
    let poll_task = tokio::spawn(async move {
        actor.poll(|| poll_at).await;
        actor
    });

    tokio::time::timeout(Duration::from_secs(60), gate.entered.notified())
        .await
        .unwrap();
    r.output.seek(1, 25_000, 2).unwrap();
    r.mock.firmware.lock().unwrap().info_gate = None;
    gate.release.notify_one();
    r.actor = poll_task.await.unwrap();

    assert!(r.output.lost().is_none());
}

/// Rule 6: explicit listener actions (play, pause, seek, volume, load) go out
/// directly without pre-command guard probes.
#[tokio::test]
async fn rule6_explicit_listener_actions_are_unguarded() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.firmware.lock().unwrap().calls.clear();

    r.output.pause();
    r.output.play();
    r.output.seek(1, 15_000, 2).unwrap();
    r.output.set_output_volume(
        0.5,
        false,
        VolumeAsked {
            volume: true,
            muted: false,
        },
    );
    r.flush().await;

    let calls: Vec<_> = r
        .mock
        .firmware
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(action, _)| action.clone())
        .collect();
    assert!(
        !calls
            .iter()
            .any(|a| a == "GetInfoEx" || a == "GetTransportInfo")
    );
    assert!(calls.contains(&"Pause".to_owned()));
    assert!(calls.contains(&"Play".to_owned()));
    assert!(calls.contains(&"Seek".to_owned()));
    assert!(calls.contains(&"SetVolume".to_owned()));
}

/// Rule 7: never send Stop when the speaker already reports STOPPED or
/// NO_MEDIA_PRESENT (including during unconfirmed startup), while still revoking
/// the stream lease immediately.
#[tokio::test]
async fn rule7_never_sends_stop_when_already_stopped_or_no_media_present() {
    for stage in ["unconfirmed_startup", "confirmed_paused", "active_playing"] {
        for state in ["STOPPED", "NO_MEDIA_PRESENT"] {
            let mut r = Rig::new(false).await;
            r.load(0).await;
            match stage {
                "unconfirmed_startup" => {}
                "confirmed_paused" => {
                    r.output.pause();
                    r.flush().await;
                    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
                    r.poll(5000).await;
                }
                _ => {
                    r.playing().await;
                }
            }
            let ours = r.uri();
            r.mock.set("CurrentTransportState", state);
            r.mock.firmware.lock().unwrap().calls.clear();

            r.output.unload();
            r.flush().await;

            assert!(
                r.calls("Stop", "InstanceID").is_empty(),
                "Stop sent when already {state} ({stage})"
            );
            assert!(!r.live(&ours));
        }
    }
}

/// Table-driven verification of `(phase, medium, uri, state)` -> `(verdict, guard_sends)`.
#[tokio::test]
async fn classify_truth_table_over_medium_uri_state_and_phase() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PhaseKind {
        StartupUnconfirmedInDeadline,
        StartupUnconfirmedPastDeadline,
        StartupPausedUnconfirmed,
        StartupPausedConfirmed,
        ActivePlaying,
        ActivePaused,
        ActiveSeekSettling,
        ActivePauseSettling,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum UriKind {
        Ours,
        Next,
        Empty,
        Foreign,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Expected {
        Ours,
        Settling,
        StartupFailed,
        Drained,
        TakenOver,
    }

    let cases: &[(PhaseKind, &str, UriKind, &str, Expected, bool)] = &[
        // Startup unconfirmed inside deadline
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "TRANSITIONING",
            Expected::Settling,
            true,
        ),
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "THIRD-DLNA",
            UriKind::Foreign,
            "PLAYING",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::StartupUnconfirmedInDeadline,
            "SPOTIFY",
            UriKind::Ours,
            "PLAYING",
            Expected::Settling,
            false,
        ),
        // Startup unconfirmed past deadline
        (
            PhaseKind::StartupUnconfirmedPastDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::StartupFailed,
            false,
        ),
        (
            PhaseKind::StartupUnconfirmedPastDeadline,
            "THIRD-DLNA",
            UriKind::Ours,
            "TRANSITIONING",
            Expected::StartupFailed,
            true,
        ),
        // Startup paused unconfirmed (deadline=None, confirmed=false)
        (
            PhaseKind::StartupPausedUnconfirmed,
            "THIRD-DLNA",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::StartupPausedUnconfirmed,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::StartupPausedUnconfirmed,
            "THIRD-DLNA",
            UriKind::Foreign,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::StartupPausedUnconfirmed,
            "SONGLIST-NETWORK",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        // Startup paused confirmed (deadline=None, confirmed=true)
        (
            PhaseKind::StartupPausedConfirmed,
            "THIRD-DLNA",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::StartupPausedConfirmed,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::StartupPausedConfirmed,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::TakenOver,
            false,
        ),
        // Active playing (mid-track at 10 s of 60 s): shows the asymmetry
        // between observe (deny-list) and guarded send (positive THIRD-DLNA/"").
        (
            PhaseKind::ActivePlaying,
            "",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD_DLNA",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "third dlna",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Ours,
            "TRANSITIONING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Next,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePlaying,
            "NETWORK",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "Future firmware value",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "SONGLIST-NETWORK",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "SONGLIST-LOCAL",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "SONGLIST-LOCAL_TF",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "RADIO-NETWORK",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "QPLAY",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "Samba",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "PHONO",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "AUXIN",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "RCA",
            UriKind::Ours,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Foreign,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Empty,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePlaying,
            "THIRD-DLNA",
            UriKind::Empty,
            "PLAYING",
            Expected::TakenOver,
            false,
        ),
        // Active paused (confirmed, outside pause settle)
        (
            PhaseKind::ActivePaused,
            "THIRD-DLNA",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::ActivePaused,
            "THIRD-DLNA",
            UriKind::Ours,
            "PLAYING",
            Expected::Ours,
            true,
        ),
        (
            PhaseKind::ActivePaused,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePaused,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActivePaused,
            "AIRPLAY",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::TakenOver,
            false,
        ),
        // Active seek settling (Rule 4 + empty URI tolerance)
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "TRANSITIONING",
            Expected::Settling,
            true,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Empty,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Empty,
            "PLAYING",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "SPOTIFY",
            UriKind::Ours,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        (
            PhaseKind::ActiveSeekSettling,
            "THIRD-DLNA",
            UriKind::Foreign,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
        // Active pause settling (Rule 4 + empty URI tolerance)
        (
            PhaseKind::ActivePauseSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActivePauseSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "NO_MEDIA_PRESENT",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActivePauseSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "TRANSITIONING",
            Expected::Settling,
            true,
        ),
        (
            PhaseKind::ActivePauseSettling,
            "THIRD-DLNA",
            UriKind::Empty,
            "STOPPED",
            Expected::Settling,
            false,
        ),
        (
            PhaseKind::ActivePauseSettling,
            "THIRD-DLNA",
            UriKind::Ours,
            "PAUSED_PLAYBACK",
            Expected::Ours,
            false,
        ),
        (
            PhaseKind::ActivePauseSettling,
            "SPOTIFY",
            UriKind::Ours,
            "STOPPED",
            Expected::TakenOver,
            false,
        ),
    ];

    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    let ours = r.uri();
    let next = r.queue().await;

    for &(phase, medium, uri_kind, state, expected, expect_guard) in cases {
        let base = Instant::now();
        let timing = Timing::default();
        let mut s = lock(&r.output.shared);
        let session = s.loaded_mut().unwrap();
        session.current.position = 10_000;
        session.transport = state::Setting::default();
        let eval_now = match phase {
            PhaseKind::StartupUnconfirmedInDeadline => {
                session.stage = LoadedStage::Starting {
                    activated: true,
                    deadline: Some(base),
                    restart_at: None,
                    confirmed: false,
                };
                base + Duration::from_secs(1)
            }
            PhaseKind::StartupUnconfirmedPastDeadline => {
                session.stage = LoadedStage::Starting {
                    activated: true,
                    deadline: Some(base),
                    restart_at: None,
                    confirmed: false,
                };
                base + Duration::from_secs(10)
            }
            PhaseKind::StartupPausedUnconfirmed => {
                session.stage = LoadedStage::Starting {
                    activated: true,
                    deadline: None,
                    restart_at: None,
                    confirmed: false,
                };
                base
            }
            PhaseKind::StartupPausedConfirmed => {
                session.stage = LoadedStage::Starting {
                    activated: true,
                    deadline: None,
                    restart_at: None,
                    confirmed: true,
                };
                base
            }
            PhaseKind::ActivePlaying => {
                session.stage = LoadedStage::Active {
                    playing: true,
                    clock: PlaybackClock::Steady,
                };
                base
            }
            PhaseKind::ActivePaused => {
                session.stage = LoadedStage::Active {
                    playing: false,
                    clock: PlaybackClock::Steady,
                };
                base
            }
            PhaseKind::ActiveSeekSettling => {
                session.stage = LoadedStage::Active {
                    playing: true,
                    clock: PlaybackClock::Settling {
                        until: base + timing.seek_settle,
                        from_rel: Some(10_000),
                    },
                };
                base + Duration::from_secs(1)
            }
            PhaseKind::ActivePauseSettling => {
                session.stage = LoadedStage::Active {
                    playing: true,
                    clock: PlaybackClock::Steady,
                };
                session
                    .transport
                    .command(false, base + timing.control_settle);
                base + Duration::from_secs(1)
            }
        };
        let uri = match uri_kind {
            UriKind::Ours => ours.clone(),
            UriKind::Next => next.clone(),
            UriKind::Empty => String::new(),
            UriKind::Foreign => "http://127.0.0.1/foreign.flac".into(),
        };
        let info = upnp::Info {
            state: state.into(),
            medium: medium.into(),
            uri,
            position_ms: Some(10_000),
            duration_ms: Some(60_000),
            ..Default::default()
        };
        let actual = match session.classify(&info, timing, eval_now) {
            SampleVerdict::Ours => Expected::Ours,
            SampleVerdict::Settling => Expected::Settling,
            SampleVerdict::StartupFailed(_) => Expected::StartupFailed,
            SampleVerdict::Drained(_) => Expected::Drained,
            SampleVerdict::TakenOver(_) => Expected::TakenOver,
        };
        assert_eq!(
            actual, expected,
            "classify mismatch for ({phase:?}, {medium:?}, {uri_kind:?}, {state})"
        );
        assert_eq!(
            session.our_uris().allows_guarded_send(&info),
            expect_guard,
            "guard mismatch for ({phase:?}, {medium:?}, {uri_kind:?}, {state})"
        );
    }

    // Separate EOF drain vs early-STOPPED cells (B1: never trust STOPPED's RelTime).
    let base = Instant::now();
    let mut s = lock(&r.output.shared);
    let session = s.loaded_mut().unwrap();
    session.stage = LoadedStage::Active {
        playing: true,
        clock: PlaybackClock::Steady,
    };
    session.transport = state::Setting::default();
    session.current.position = 10_000;
    session.current.sampled = Some(base);
    let stopped_at_duration = upnp::Info {
        state: "STOPPED".into(),
        medium: "THIRD-DLNA".into(),
        uri: ours,
        position_ms: Some(60_000),
        duration_ms: Some(60_000),
        ..Default::default()
    };
    assert!(matches!(
        session.classify(
            &stopped_at_duration,
            Timing::default(),
            base + Duration::from_secs(1),
        ),
        SampleVerdict::TakenOver(_)
    ));
    session.current.position = 58_000;
    session.current.sampled = Some(base);
    assert!(matches!(
        session.classify(
            &stopped_at_duration,
            Timing::default(),
            base + Duration::from_secs(1),
        ),
        SampleVerdict::Drained(60_000)
    ));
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
    player_id: ritornel_contract::Id,
    track_id: ritornel_contract::Id,
    second_track_id: Option<ritornel_contract::Id>,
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
    async fn new() -> Self {
        Self::setup(false).await
    }

    async fn new_long_tracks() -> Self {
        Self::setup(true).await
    }

    async fn setup(long_wavs: bool) -> Self {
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
        if long_wavs {
            write_silent_wav(&music.join("01-first.wav"), 30, 0x80);
            write_silent_wav(&music.join("02-second.wav"), 30, 0x81);
        } else {
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.flac");
            std::fs::copy(fixture, music.join("a.flac")).unwrap();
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
        let mut tracks = library
            .list_tracks(&Default::default())
            .unwrap()
            .items
            .into_iter()
            .map(|t| Id::from(t.track_id));
        let track_id = tracks.next().unwrap();
        let second_track_id = tracks.next();

        let mock = Mock::new().await;
        let device = mock.device().await;
        let id = device.player_id;
        let (devices_tx, devices) = watch::channel(Devices::from([(id, device)]));
        let tokens = StreamTokens::default();
        let (backend, actor) = UpnpBackend::prepare_actor(
            id,
            devices,
            "127.0.0.1:4747".parse().unwrap(),
            tokens.clone(),
            Timing {
                guard_retry: Duration::ZERO,
                ..Timing::default()
            },
        )
        .unwrap();
        let mono = Arc::new(AtomicI64::new(1_000));
        let setup = PlayerSetup {
            server_id: identity.server_id,
            player_id: id,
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
            Player::restore(setup, Box::new(backend), &server, Some(library.store())).unwrap();
        Self {
            _scratch: scratch,
            _devices: devices_tx,
            tokens,
            server,
            library,
            mock,
            actor,
            player,
            player_id: id,
            track_id,
            second_track_id,
            mono,
            clock: Instant::now(),
        }
    }

    async fn flush(&mut self) {
        while let Ok(cmd) = self.actor.commands.try_recv() {
            self.actor.control(cmd).await;
        }
    }

    async fn poll(&mut self, advance_ms: u64) {
        self.clock += Duration::from_millis(advance_ms);
        let at = self.clock;
        self.actor.poll(|| at).await;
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

    fn play_track(&mut self, n: u8) {
        let track_id = self.track_id;
        self.play_tracks(n, vec![track_id]);
    }

    fn play_tracks(&mut self, n: u8, tracks: Vec<ritornel_contract::Id>) {
        use ritornel_playback::{ContextKind, PlayTracks};
        self.player
            .play(
                Self::req(n, "playback.play"),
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
            .filter(|(n, _)| n == action)
            .count()
    }
}

#[tokio::test]
async fn player_idle_close_after_takeover_sends_nothing() {
    use crate::external::mock::StartupPauseMode;
    use ritornel_playback::CLOSE_OUTPUT_AFTER_MS;
    use std::sync::atomic::Ordering;

    let mut rig = PlayerRig::new().await;
    rig.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;

    rig.play_track(10);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "TRANSITIONING");
    rig.player
        .pause(PlayerRig::req(11, "playback.pause"), &rig.server)
        .unwrap();
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1000).await;
    rig.poll(5000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert!(rig.player.state().output_failing.is_none());

    // Takeover lands between the last poll and the 30 s idle close.
    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.firmware.lock().unwrap().calls.clear();
    rig.mono.fetch_add(CLOSE_OUTPUT_AFTER_MS, Ordering::Relaxed);

    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.mock.firmware.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn player_handoff_take_verifies_renderer_state_before_pausing() {
    use ritornel_contract::{CommandId, Id, LinkHandoffParams, PlaybackMoveParams, PlayerId};

    // 1. Handoff Take while speaker is TRANSITIONING on our URI still sends Pause.
    let mut rig = PlayerRig::new().await;
    rig.play_track(20);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
    rig.mock.set("CurrentTransportState", "TRANSITIONING");
    rig.mock.firmware.lock().unwrap().calls.clear();

    let mut events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Take {
                movement: PlaybackMoveParams {
                    command_id: CommandId::from(Id::from_bytes([21; 16])),
                    from_player_id: PlayerId::from(rig.player_id),
                    to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
                    entry_id: entry_id.into(),
                },
            },
            &rig.server,
            &mut events,
        )
        .unwrap();
    rig.flush().await;
    assert_eq!(rig.calls("Pause"), 1);
    assert!(rig.player.state().output_failing.is_none());

    // 2. Handoff Take after takeover sends no Pause and surfaces TakenOver.
    let mut rig = PlayerRig::new().await;
    rig.play_track(30);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
    rig.mock.set("PlayMedium", "SPOTIFY");
    rig.mock.set("TrackURI", "spotify:track:789");
    rig.mock.firmware.lock().unwrap().calls.clear();

    let mut events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Take {
                movement: PlaybackMoveParams {
                    command_id: CommandId::from(Id::from_bytes([31; 16])),
                    from_player_id: PlayerId::from(rig.player_id),
                    to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
                    entry_id: entry_id.into(),
                },
            },
            &rig.server,
            &mut events,
        )
        .unwrap();
    rig.flush().await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert_eq!(rig.calls("Pause"), 0);
    let failing = rig.player.state().output_failing.unwrap();
    assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    assert_eq!(failing.source.as_deref(), Some("Spotify"));
}

/// Connecting-window handoff repro through `Player::handoff(Take)`: both
/// `STOPPED` (defers Pause via retry arming) and `TRANSITIONING` (refuses Pause
/// with 701 then retries) pause once the speaker enters `PLAYING` with zero
/// `RemoteResumed`.
#[tokio::test]
async fn player_handoff_take_during_connecting_window_pauses_without_remote_resumed() {
    use crate::external::mock::StartupPauseMode;
    use ritornel_contract::{CommandId, Id, LinkHandoffParams, PlaybackMoveParams, PlayerId};
    use ritornel_playback::Status;

    for (connecting_state, initial_pauses, total_pauses) in
        [("STOPPED", 0, 1), ("TRANSITIONING", 1, 2)]
    {
        let mut rig = PlayerRig::new().await;
        rig.mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;

        rig.play_track(40);
        rig.flush().await;
        rig.mock.set("CurrentTransportState", connecting_state);
        let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
        rig.mock.firmware.lock().unwrap().calls.clear();

        let mut events = Vec::new();
        rig.player
            .handoff(
                LinkHandoffParams::Take {
                    movement: PlaybackMoveParams {
                        command_id: CommandId::from(Id::from_bytes([41; 16])),
                        from_player_id: PlayerId::from(rig.player_id),
                        to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
                        entry_id: entry_id.into(),
                    },
                },
                &rig.server,
                &mut events,
            )
            .unwrap();
        rig.flush().await;
        assert_eq!(rig.calls("Pause"), initial_pauses, "{connecting_state}");

        // Speaker finishes connecting and starts playing; poll retries Pause and settles paused.
        rig.mock.set("CurrentTransportState", "PLAYING");
        rig.poll(1000).await;
        assert_eq!(rig.calls("Pause"), total_pauses, "{connecting_state}");
        assert_eq!(
            rig.mock
                .firmware
                .lock()
                .unwrap()
                .info
                .get("CurrentTransportState")
                .map(String::as_str),
            Some("PAUSED_PLAYBACK")
        );
        rig.poll(5000).await;
        rig.player
            .tick(&rig.server, Some(rig.library.store()))
            .unwrap();
        assert_eq!(rig.player.state().status, Status::Paused);
        assert!(rig.player.state().output_failing.is_none());
    }
}

#[tokio::test]
async fn resume_after_confirmed_startup_pause_tolerates_transient_stopped() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1000).await;
    assert!(r.output.lost().is_none());

    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(1000).await;

    assert!(r.output.lost().is_none());
    assert!(!lock(&r.output.shared).was_taken_over);
}

#[tokio::test]
async fn resume_after_confirmed_startup_pause_times_out_if_stuck_transitioning() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5000).await;

    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "TRANSITIONING");
    r.poll(40_000).await;

    let fault = r.output.lost().unwrap().fault.unwrap();
    assert_eq!(fault.reason, OutputProblemReason::Unreachable);
}

/// B1 (a): a takeover while playing that reports `STOPPED` with our URI, `THIRD-DLNA`,
/// `RelTime == TrackDuration`, and sticky `SpotifyActive=1` faults `TakenOver`, sends
/// no SOAP commands, and does not advance the queue to entry 2.
#[tokio::test]
async fn b1_early_stopped_with_reltime_equal_duration_is_takeover_and_does_not_advance() {
    let mut rig = PlayerRig::new_long_tracks().await;
    let first = rig.track_id;
    let second = rig.second_track_id.unwrap();
    rig.mock.set("TrackDuration", "00:00:30");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(50, vec![first, second]);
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
    assert!(rig.player.state().output_failing.is_none());

    // Fact 1 + 2: AirPlay/Spotify takeover initially reports STOPPED on our URI
    // with RelTime == TrackDuration and sticky SpotifyActive=1.
    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:00:30");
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

/// B1 (b): the same early `STOPPED` (`RelTime == TrackDuration`, sticky `SpotifyActive=1`)
/// is tolerated as `Settling` while load, seek, or pause settle windows are open, and
/// faults once each window closes.
#[tokio::test]
async fn b1_early_stopped_with_reltime_equal_duration_in_and_after_settle_windows() {
    // 1. Load settle window: tolerated inside startup deadline, StartupFailed after.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("PlayMedium", "THIRD-DLNA");
    r.mock.set("TrackDuration", "00:01:00");
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("SpotifyActive", "1");
    r.poll(1_000).await;
    assert!(r.output.lost().is_none());
    r.poll(5_000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::Unreachable
    );

    // 2. Seek settle window: tolerated inside SEEK_SETTLE, TakenOver after.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:08");
    r.poll(8_000).await;
    r.output.seek(1, 15_000, 2).unwrap();
    r.flush().await;
    r.clock = Instant::now();
    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("PlayMedium", "THIRD-DLNA");
    r.mock.set("TrackDuration", "00:01:00");
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("SpotifyActive", "1");
    r.poll(1_000).await;
    assert!(r.output.lost().is_none());
    assert!(r.output.drain().iter().all(|e| !matches!(
        e,
        Event::Ended {
            end: End::Drained,
            ..
        }
    )));
    r.poll(3_000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );

    // 3. Pause settle window: tolerated inside CONTROL_SETTLE, TakenOver after.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:08");
    r.poll(8_000).await;
    r.output.pause();
    r.flush().await;
    r.clock = Instant::now();
    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("PlayMedium", "THIRD-DLNA");
    r.mock.set("TrackDuration", "00:01:00");
    r.mock.set("RelTime", "00:01:00");
    r.mock.set("SpotifyActive", "1");
    r.poll(1_000).await;
    assert!(r.output.lost().is_none());
    r.poll(4_000).await;
    assert_eq!(
        r.output.lost().unwrap().fault.unwrap().reason,
        OutputProblemReason::TakenOver
    );
}

/// B1 (c): a real natural end with our own clock advanced drains entry 1 and loads entry 2.
#[tokio::test]
async fn b1_real_natural_end_with_clock_advanced_drains_and_loads_next_entry() {
    let mut rig = PlayerRig::new_long_tracks().await;
    let first = rig.track_id;
    let second = rig.second_track_id.unwrap();
    rig.mock.set("TrackDuration", "00:00:30");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(55, vec![first, second]);
    rig.flush().await;
    let entry1_id = rig.player.state().current.as_ref().unwrap().entry_id;

    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:29");
    rig.poll(29_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;
    rig.mock.firmware.lock().unwrap().calls.clear();

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:00:30");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert!(rig.player.state().output_failing.is_none());
    let entry2_id = rig.player.state().current.as_ref().unwrap().entry_id;
    assert_ne!(entry2_id, entry1_id);
    assert_eq!(rig.calls("SetAVTransportURI"), 1);
    assert_eq!(rig.calls("Play"), 1);
}

/// B1 (d): a real natural end with nothing queued drains and stops cleanly.
#[tokio::test]
async fn b1_real_natural_end_with_nothing_queued_drains_and_stops() {
    use ritornel_playback::Status;

    let mut rig = PlayerRig::new_long_tracks().await;
    let first = rig.track_id;
    rig.mock.set("TrackDuration", "00:00:30");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(58, vec![first]);
    rig.flush().await;
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.mock.set("RelTime", "00:00:29");
    rig.poll(29_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("RelTime", "00:00:30");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    rig.flush().await;

    assert_eq!(rig.player.state().status, Status::Stopped);
    assert!(rig.player.state().output_failing.is_none());
    assert!(matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle));
}

/// B2: after a withheld handoff `Pause` (both probe unanswered twice and unrecognised
/// `PlayMedium`), subsequent `PLAYING` polls past `CONTROL_SETTLE` do not emit
/// `RemoteResumed`, so `Release` unloads the session, revokes the lease, and stops playing.
#[tokio::test]
async fn b2_withheld_handoff_pause_does_not_remote_resume_and_release_unloads() {
    use ritornel_contract::{CommandId, Id, LinkHandoffParams, PlaybackMoveParams, PlayerId};
    use ritornel_playback::Status;

    for trigger in ["unanswered_twice", "unrecognised_medium"] {
        let mut rig = PlayerRig::new_long_tracks().await;
        rig.mock.set("TrackDuration", "00:00:30");
        rig.mock.set("RelTime", "00:00:00");
        {
            let mut s = lock(&rig.actor.shared);
            s.timing.guard_probe_timeout = Duration::from_millis(40);
            s.timing.guard_retry = Duration::from_millis(10);
        }

        rig.play_track(60);
        rig.flush().await;
        let uri = rig.current_uri();
        rig.mock.set("CurrentTransportState", "PLAYING");
        rig.poll(1_000).await;
        rig.player
            .tick(&rig.server, Some(rig.library.store()))
            .unwrap();
        let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
        assert!(rig.live(&uri));

        if trigger == "unanswered_twice" {
            rig.mock.firmware.lock().unwrap().ignore_info = true;
        } else {
            rig.mock.set("PlayMedium", "SOMETHING-NEW");
        }
        rig.mock.firmware.lock().unwrap().calls.clear();

        let movement = PlaybackMoveParams {
            command_id: CommandId::from(Id::from_bytes([61; 16])),
            from_player_id: PlayerId::from(rig.player_id),
            to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
            entry_id: entry_id.into(),
        };
        let mut events = Vec::new();
        rig.player
            .handoff(
                LinkHandoffParams::Take { movement },
                &rig.server,
                &mut events,
            )
            .unwrap();
        rig.flush().await;
        assert_eq!(rig.calls("Pause"), 0, "{trigger}");

        // Speaker remains PLAYING; polls past CONTROL_SETTLE must not emit RemoteResumed.
        if trigger == "unanswered_twice" {
            rig.mock.firmware.lock().unwrap().ignore_info = false;
        }
        rig.mock.set("RelTime", "00:00:06");
        rig.poll(5_000).await;
        rig.player
            .tick(&rig.server, Some(rig.library.store()))
            .unwrap();
        assert_eq!(rig.player.state().status, Status::Paused, "{trigger}");

        // Release must unload the session, revoke the stream lease, and leave the hub stopped.
        let mut release_events = Vec::new();
        rig.player
            .handoff(
                LinkHandoffParams::Release { movement },
                &rig.server,
                &mut release_events,
            )
            .unwrap();
        rig.flush().await;

        assert!(
            matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle),
            "{trigger}"
        );
        assert!(!rig.live(&uri), "{trigger}");
        assert_eq!(rig.player.state().status, Status::Stopped, "{trigger}");
        assert!(rig.player.state().current.is_none(), "{trigger}");
        if trigger == "unrecognised_medium" {
            assert_eq!(rig.calls("Stop"), 0, "{trigger}");
        }
    }
}

/// Retried `Pause` (`RetryPause`) requires `allows_guarded_send`: a handoff that arms
/// retry during connecting must not send `Pause` if `PLAYING` arrives on an unrecognised
/// medium, and must still withhold `RemoteResumed` so `Release` unloads cleanly.
#[tokio::test]
async fn retried_pause_requires_allows_guarded_send_and_withholds_on_unrecognised_medium() {
    use ritornel_contract::{CommandId, Id, LinkHandoffParams, PlaybackMoveParams, PlayerId};
    use ritornel_playback::Status;

    let mut rig = PlayerRig::new_long_tracks().await;
    rig.mock.set("TrackDuration", "00:00:30");
    rig.play_track(70);
    rig.flush().await;
    let uri = rig.current_uri();
    rig.mock.set("CurrentTransportState", "STOPPED");
    let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
    rig.mock.firmware.lock().unwrap().calls.clear();

    let movement = PlaybackMoveParams {
        command_id: CommandId::from(Id::from_bytes([71; 16])),
        from_player_id: PlayerId::from(rig.player_id),
        to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
        entry_id: entry_id.into(),
    };
    let mut events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Take { movement },
            &rig.server,
            &mut events,
        )
        .unwrap();
    rig.flush().await;
    assert_eq!(rig.calls("Pause"), 0);

    // Speaker transitions to PLAYING with an unrecognised medium: RetryPause must not fire
    // and RemoteResumed must stay suppressed until Release.
    rig.mock.set("PlayMedium", "SOMETHING-NEW");
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.poll(5_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert_eq!(rig.calls("Pause"), 0);
    assert_eq!(rig.player.state().status, Status::Paused);

    let mut release_events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Release { movement },
            &rig.server,
            &mut release_events,
        )
        .unwrap();
    rig.flush().await;
    assert!(matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle));
    assert!(!rig.live(&uri));
    assert_eq!(rig.calls("Stop"), 0);
    assert_eq!(rig.player.state().status, Status::Stopped);
}

/// Poll-driven relocation accepts `PLAYING`, `TRANSITIONING`, and `PAUSED_PLAYBACK`
/// on our URI with a DLNA/empty medium and no external source, while still blocking
/// `STOPPED`, `NO_MEDIA_PRESENT`, unrecognised media, and foreign sources.
#[tokio::test]
async fn relocation_requires_allows_guarded_send() {
    for (medium, state) in [
        ("SOMETHING-NEW", "PLAYING"),
        ("THIRD-DLNA", "STOPPED"),
        ("THIRD-DLNA", "NO_MEDIA_PRESENT"),
        ("SPOTIFY", "PAUSED_PLAYBACK"),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        if state == "PAUSED_PLAYBACK" {
            r.output.pause();
            r.flush().await;
        }
        r.mock.set("PlayMedium", medium);
        r.mock.set("CurrentTransportState", state);
        r.mock.firmware.lock().unwrap().calls.clear();

        let new_ip = "127.0.0.2".parse().unwrap();
        r.devices.send_modify(|devices| {
            devices
                .values_mut()
                .next()
                .unwrap()
                .control
                .device
                .renderer_ip = new_ip;
        });
        r.poll(1_000).await;

        assert!(
            r.calls("SetAVTransportURI", "CurrentURI").is_empty(),
            "relocation must not send SetAVTransportURI for ({medium}, {state})"
        );
        assert!(
            r.calls("Play", "InstanceID").is_empty(),
            "relocation must not send Play for ({medium}, {state})"
        );
    }

    // Normalised DLNA medium while PLAYING relocates with SetAVTransportURI + Play;
    // DLNA or empty medium while PAUSED_PLAYBACK relocates with SetAVTransportURI only.
    for (medium, state, standard, expected_plays) in [
        ("third dlna", "PLAYING", false, 1),
        ("THIRD-DLNA", "PAUSED_PLAYBACK", false, 0),
        ("", "PAUSED_PLAYBACK", true, 0),
    ] {
        let mut r = Rig::new(false).await;
        if standard {
            r.mock.firmware.lock().unwrap().standard = true;
        }
        r.load(0).await;
        r.playing().await;
        if state == "PAUSED_PLAYBACK" {
            r.output.pause();
            r.flush().await;
            r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
            r.poll(1_000).await;
        }
        let old_uri = r.uri();
        r.mock.set("PlayMedium", medium);
        r.mock.firmware.lock().unwrap().calls.clear();
        let new_ip = "127.0.0.2".parse().unwrap();
        r.devices.send_modify(|devices| {
            devices
                .values_mut()
                .next()
                .unwrap()
                .control
                .device
                .renderer_ip = new_ip;
        });
        r.poll(1_000).await;
        let new_uri = r.uri();
        assert_ne!(new_uri, old_uri, "({medium}, {state})");
        assert_eq!(
            r.calls("SetAVTransportURI", "CurrentURI").len(),
            1,
            "({medium}, {state})"
        );
        assert_eq!(
            r.calls("Play", "InstanceID").len(),
            expected_plays,
            "({medium}, {state})"
        );
        let grant = r
            .output
            .tokens
            .lookup(new_uri.rsplit('/').nth(1).unwrap())
            .unwrap()
            .0;
        assert_eq!(grant.allowed_audio_ip, new_ip, "({medium}, {state})");
    }
}

/// Confirm-review blocker repro: a paused session relocates when the speaker's
/// IP changes, rebinds its stream grant to the new address, survives subsequent
/// polls without faulting, and resumes at the same position on Play.
#[tokio::test]
async fn paused_session_relocates_on_ip_change_and_resumes_at_same_place() {
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:12");
    r.poll(12_000).await;
    r.output.drain();

    r.output.pause();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1_000).await;
    let old_uri = r.uri();
    r.mock.firmware.lock().unwrap().calls.clear();

    let new_ip = "127.0.0.2".parse().unwrap();
    r.devices.send_modify(|devices| {
        devices
            .values_mut()
            .next()
            .unwrap()
            .control
            .device
            .renderer_ip = new_ip;
    });
    // Two polls while paused: first relocates, second stays cleanly paused.
    r.poll(5_000).await;
    r.poll(5_000).await;

    let new_uri = r.uri();
    assert_ne!(new_uri, old_uri);
    assert!(!r.live(&old_uri));
    assert!(r.live(&new_uri));
    let grant = r
        .output
        .tokens
        .lookup(new_uri.rsplit('/').nth(1).unwrap())
        .unwrap()
        .0;
    assert_eq!(grant.allowed_audio_ip, new_ip);
    assert_eq!(r.calls("SetAVTransportURI", "CurrentURI"), [new_uri]);
    assert!(r.calls("Play", "InstanceID").is_empty());
    assert!(r.output.lost().is_none());

    // Listener presses Play: resumes at 00:00:12 on the new address.
    r.output.play();
    r.flush().await;
    assert_eq!(r.calls("Play", "InstanceID").len(), 1);
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:00");
    r.poll(1_000).await;
    assert_eq!(r.calls("Seek", "Target"), ["00:00:12"]);
    assert_eq!(r.output.progress().played, Played::Millis(12_000));
    assert!(r.output.lost().is_none());
}

/// EOF duration uses the larger of catalogue duration and speaker `TrackDuration`
/// (or either alone when the other is absent or zero): fail closed when mismatched.
#[tokio::test]
async fn eof_duration_uses_larger_of_catalogue_and_speaker() {
    // 1. Catalogue shorter (30 s) than speaker TrackDuration (60 s), takeover at
    //    35 s between the two: must fault TakenOver, send nothing, stay on entry 1.
    let mut rig = PlayerRig::new_long_tracks().await;
    let first = rig.track_id;
    let second = rig.second_track_id.unwrap();
    rig.mock.set("TrackDuration", "00:01:00");
    rig.mock.set("RelTime", "00:00:00");

    rig.play_tracks(80, vec![first, second]);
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
    assert!(rig.player.state().output_failing.is_none());

    rig.mock.set("CurrentTransportState", "STOPPED");
    rig.mock.set("PlayMedium", "THIRD-DLNA");
    rig.mock.set("RelTime", "00:01:00");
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

    // 2. Catalogue longer (60 s) than real audio (50 s) by more than EOF_MARGIN_MS:
    //    real end at 50 s reads as TakenOver (pinned known fail-closed limit).
    let mut r = Rig::new(false).await;
    r.mock.set("TrackDuration", "00:00:50");
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:50");
    r.poll(50_000).await;
    r.output.drain();
    r.mock.firmware.lock().unwrap().calls.clear();

    r.mock.set("CurrentTransportState", "STOPPED");
    r.mock.set("RelTime", "00:00:50");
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
    assert!(r.calls("SetAVTransportURI", "CurrentURI").is_empty());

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
        assert!(
            r.output.drain().iter().any(|e| matches!(
                e,
                Event::Ended {
                    end: End::Drained,
                    ..
                }
            )),
            "real end with cat_duration={cat_duration:?}"
        );
    }
}

/// Hardware Play pressed on the speaker between handoff `Take` and `Release` is
/// suppressed while `handoff_paused` is set, and `Release` stops it through the guard.
#[tokio::test]
async fn handoff_resume_pressed_at_speaker_between_take_and_release_is_suppressed_and_stopped() {
    use ritornel_contract::{CommandId, Id, LinkHandoffParams, PlaybackMoveParams, PlayerId};
    use ritornel_playback::Status;

    let mut rig = PlayerRig::new_long_tracks().await;
    rig.mock.set("TrackDuration", "00:00:30");
    rig.play_track(85);
    rig.flush().await;
    let uri = rig.current_uri();
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.poll(1_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    let entry_id = rig.player.state().current.as_ref().unwrap().entry_id;
    rig.mock.firmware.lock().unwrap().calls.clear();

    let movement = PlaybackMoveParams {
        command_id: CommandId::from(Id::from_bytes([86; 16])),
        from_player_id: PlayerId::from(rig.player_id),
        to_player_id: PlayerId::from(Id::from_bytes([9; 16])),
        entry_id: entry_id.into(),
    };
    let mut events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Take { movement },
            &rig.server,
            &mut events,
        )
        .unwrap();
    rig.flush().await;
    assert_eq!(rig.calls("Pause"), 1);

    // Someone presses hardware Play on the speaker before Release.
    rig.mock.set("CurrentTransportState", "PLAYING");
    rig.mock.set("RelTime", "00:00:06");
    rig.poll(5_000).await;
    rig.player
        .tick(&rig.server, Some(rig.library.store()))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Release still unloads, revokes the lease, and stops the speaker via the guard.
    let mut release_events = Vec::new();
    rig.player
        .handoff(
            LinkHandoffParams::Release { movement },
            &rig.server,
            &mut release_events,
        )
        .unwrap();
    rig.flush().await;

    assert_eq!(rig.calls("Stop"), 1);
    assert!(!rig.live(&uri));
    assert!(matches!(lock(&rig.actor.shared).phase, TrackPhase::Idle));
    assert_eq!(rig.player.state().status, Status::Stopped);
}

/// Kills four `handoff_paused` mutants: clearing on `play()`, clearing on `pause()`,
/// clearing on `relocate()`, and skipping deferred next-track advertisement while set.
#[tokio::test]
async fn handoff_flag_is_cleared_by_play_pause_relocate_and_blocks_deferred_next() {
    // 1. Cleared on play(): subsequent PLAYING polls credit position again.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("RelTime", "00:00:05");
    r.poll(5_000).await;
    r.output.pause_for_handoff();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(1_000).await;
    r.output.play();
    r.flush().await;
    r.mock.set("CurrentTransportState", "PLAYING");
    r.mock.set("RelTime", "00:00:10");
    r.poll(5_000).await;
    assert_eq!(r.output.progress().played, Played::Millis(10_000));

    // 2. Cleared on explicit pause(): a hardware resume later emits RemoteResumed.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause_for_handoff();
    r.flush().await;
    r.output.pause();
    r.flush().await;
    r.clock = Instant::now();
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    r.poll(5_000).await;
    r.output.drain();
    r.mock.set("CurrentTransportState", "PLAYING");
    r.poll(5_000).await;
    assert!(r.output.drain().contains(&Event::RemoteResumed));

    // 3. Cleared on relocate(): IP change clears the handoff flag on the relocated session.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.output.pause_for_handoff();
    r.flush().await;
    assert!(lock(&r.output.shared).loaded().unwrap().handoff_paused);
    r.mock.set("CurrentTransportState", "PAUSED_PLAYBACK");
    let new_ip = "127.0.0.2".parse().unwrap();
    r.devices.send_modify(|devices| {
        devices
            .values_mut()
            .next()
            .unwrap()
            .control
            .device
            .renderer_ip = new_ip;
    });
    r.poll(5_000).await;
    assert!(!lock(&r.output.shared).loaded().unwrap().handoff_paused);

    // 4. Next-track advertising (both queue_next and take_deferred_next) respects the flag.
    let mut r = Rig::new(false).await;
    r.load(0).await;
    r.playing().await;
    r.mock.set("PlayMedium", "SOMETHING-NEW");
    r.output.pause_for_handoff();
    r.flush().await;
    r.mock.firmware.lock().unwrap().calls.clear();
    assert!(
        r.output
            .queue_next(&r.audio, r.facts, &r.meta, 2)
            .unwrap()
            .is_some()
    );
    r.flush().await;
    assert!(r.calls("SetNextAVTransportURI", "NextURI").is_empty());
    r.poll(1_000).await;
    assert!(r.calls("SetNextAVTransportURI", "NextURI").is_empty());
    assert!(
        !lock(&r.output.shared)
            .loaded()
            .unwrap()
            .next
            .as_ref()
            .unwrap()
            .advertised
    );
    // Once local play() clears the flag, the next poll advertises the deferred track.
    r.output.play();
    r.flush().await;
    r.poll(1_000).await;
    assert_eq!(r.calls("SetNextAVTransportURI", "NextURI").len(), 1);
}

/// Kills removing the outer `tokio::time::timeout` in `probe_for_guard`: with
/// `guard_probe_timeout` set well below `upnp::DEFAULT_TIMEOUT` (3 s), two
/// hanging probe attempts finish far faster than `2 * DEFAULT_TIMEOUT` (6 s).
#[tokio::test]
async fn guard_probe_outer_timeout_bounds_hanging_speaker_below_upnp_default() {
    let mut r = Rig::new(false).await;
    {
        let mut s = lock(&r.output.shared);
        s.timing.guard_probe_timeout = Duration::from_millis(50);
        s.timing.guard_retry = Duration::ZERO;
    }
    r.load(0).await;
    r.playing().await;
    r.mock.firmware.lock().unwrap().ignore_info = true;
    r.mock.firmware.lock().unwrap().calls.clear();

    let started = std::time::Instant::now();
    r.output.unload();
    r.flush().await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "probe_for_guard exceeded outer timeout bound: {elapsed:?}"
    );
    assert_eq!(r.calls("GetInfoEx", "InstanceID").len(), 2);
    assert!(r.calls("Stop", "InstanceID").is_empty());
    assert!(r.output.lost().is_none());
}
