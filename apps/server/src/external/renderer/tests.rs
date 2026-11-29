use super::*;
use crate::external::mock::Mock;

struct Rig {
    mock: Mock,
    output: UpnpRenderer,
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
        let (output, actor) = UpnpRenderer::prepare_actor(
            &device,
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
            title: Some("A & B <take>".into()),
            artist: Some("The Paper Dial".into()),
            album: Some("Glass Minutes".into()),
            mime: Some("audio/flac".into()),
            duration_ms: Some(60000),
            size_bytes: facts.size_bytes,
            sample_rate_hz: Some(44100),
            bit_depth: Some(24),
            channels: Some(2),
            art_id: Some(device.player_id),
        };
        Self {
            mock,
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
    assert_eq!(r.output.progress().frames, 0);
    r.playing().await;
    assert_eq!(r.calls("Seek", "Target"), ["00:00:20"]);
    assert!(matches!(
        r.output.drain().as_slice(),
        [Event::Began { span: 1, .. }]
    ));
    r.mock.set("RelTime", "00:01:00");
    r.poll(1000).await;
    assert_eq!(r.output.progress().frames, 0);
    r.mock.set("RelTime", "00:00:22");
    r.poll(1000).await;
    assert_eq!(r.output.progress().frames, 2000);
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
    assert_eq!(r.output.progress().frames, 0);
    r.mock.set("RelTime", "00:00:12");
    r.poll(1500).await;
    assert_eq!(r.output.progress().frames, 2000);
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
    r.poll(0).await;
    r.mock.set("TrackURI", &next);
    r.poll(1000).await;
    assert!(!r.output.cancel_next());
    assert!(matches!(
        r.output.drain().as_slice(),
        [
            Event::Ended {
                span: 1,
                frames: 60000,
                end: End::Joined { next: 2 },
                ..
            },
            Event::Began { span: 2, .. }
        ]
    ));
    assert!(!r.live(&first));
    assert!(r.live(&next));
    assert_eq!(r.output.progress().frames, 0);
    r.mock.set("RelTime", "00:00:01");
    r.poll(1000).await;
    assert_eq!(r.output.progress().frames, 1000);
    // Some devices reset RelTime on Stop. The last playing sample still proves EOF.
    r.mock.set("RelTime", "00:00:59");
    r.poll(0).await;
    r.mock.set("RelTime", "00:00:00");
    r.mock.set("CurrentTransportState", "STOPPED");
    r.poll(0).await;
    assert!(matches!(
        r.output.drain().as_slice(),
        [Event::Ended {
            span: 2,
            frames: 60000,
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
        ("SpotifyActive", "1", Some("Spotify")),
        ("TrackURI", "http://127.0.0.1/other", None),
        ("CurrentTransportState", "STOPPED", None),
        ("CurrentTransportState", "NO_MEDIA_PRESENT", None),
    ] {
        let mut r = Rig::new(false).await;
        r.load(0).await;
        r.playing().await;
        let first = r.uri();
        let next = r.queue().await;
        r.mock.set(key, value);
        r.poll(0).await;
        let fault = r.output.lost().unwrap().fault.unwrap();
        assert_eq!(fault.reason, OutputProblemReason::TakenOver);
        assert_eq!(fault.source.as_deref(), source);
        assert!(!r.live(&first));
        assert!(!r.live(&next));
        r.output.unload();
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
    r.output.set_output_volume(0.65, true);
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
async fn fixed_output_keeps_its_volume_and_drop_revokes_before_stop_runs() {
    let mut r = Rig::new(true).await;
    r.load(0).await;
    r.output.set_output_volume(0.2, true);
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
    let mut actor_output = UpnpRenderer::new(
        &Handle::current(),
        &r.mock.device().await,
        r.output.endpoint,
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
