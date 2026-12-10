//! End-to-end tests for the blind ABX listening test RPCs (`abx.*`).
//!
//! Verifies:
//! - Lossy-only tracks are rejected cleanly.
//! - Lossless FLAC tracks encode, decode, cross-correlate align, and level-match
//!   into a ready ABX session with 200 waveform bins and valid DSP metrics.
//! - Server-side secrecy: `xWas`, `correct`, and `reveal` never leak while blind.
//! - Reveal exposes exact binomial `p`-value and per-trial ground truth.
//! - `reset_trials` switches mode / reveal-each behavior cleanly.
//! - Zero listening-history contamination in `library.db`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    AbxControl, AbxGet, AbxPrepare, HistoryRecent, LibraryCreate, LibraryScan, SourcesAdd,
    TracksList,
};
use ritornel_client::contract::{
    AbxAction, AbxBlindMode, AbxChoice, AbxControlParams, AbxPhase, AbxPrepareParams, AbxSlot,
    AbxSwitchMode, CONTRACT_VERSION, ClientKind, ErrorCode, Event, HelloParams,
    HistoryRecentParams, LibraryCreateParams, ListParams, NoParams, ScanStartParams,
    SourcesAddParams, TokenRole, Topic, TrackRow,
};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};

use super::support::{Scratch, WAIT, key};

fn abx_control_base(action: AbxAction) -> AbxControlParams {
    AbxControlParams {
        action,
        slot: None,
        position_ms: None,
        loop_from_position_ms: None,
        loop_to_position_ms: None,
        switch_mode: None,
        restart_on_switch: None,
        diff_boost: None,
        abxy_mode: None,
        reference_profile: None,
        volume: None,
        choice: None,
        blind_mode: None,
        trial_count: None,
        reveal_each_trial: None,
    }
}

async fn setup_server(scratch: &Scratch) -> (Server, Client, Vec<TrackRow>) {
    let run = Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 100 }),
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
    let mut client = Client::over_memory(outgoing, incoming);
    client
        .hello(&HelloParams {
            presence: None,
            name: "abx-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
    let music_dir = scratch.0.join("music");
    for (to, fixture) in [
        ("Lossless/01.flac", "a.flac"),
        ("Lossy/01.mp3", "a.retagged.mp3"),
    ] {
        let dest = music_dir.join(to);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(fixtures.join(fixture), dest).unwrap();
    }
    let music = music_dir.canonicalize().unwrap();
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: music.to_str().unwrap().to_owned(),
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

    let tracks = client
        .call::<TracksList>(&ListParams {
            offset: 0,
            limit: Some(10),
            sort: None,
            filter: None,
            text: None,
            include_sections: None,
            as_of_at_ms: None,
        })
        .await
        .unwrap()
        .items;
    (server, client, tracks)
}

#[tokio::test]
async fn abx_full_double_blind_flow_preserves_secrecy_and_never_records_history() {
    let scratch = Scratch::new("ritornel-abx-");
    let (_server, client, tracks) = setup_server(&scratch).await;
    assert_eq!(tracks.len(), 2);

    // Inspect initial idle state and available encoders.
    let initial = client.call::<AbxGet>(&NoParams {}).await.unwrap();
    assert_eq!(initial.phase, AbxPhase::Idle);
    assert!(!initial.available_profiles.is_empty());

    let Some(chosen_profile) = initial
        .available_profiles
        .iter()
        .find(|p| p.available)
        .map(|p| p.profile.clone())
    else {
        // Neither opusenc nor lame installed in this environment; nothing to encode.
        return;
    };

    // Find a lossless track and a lossy-only track from the scanned album.
    let mut lossless_id = None;
    let mut lossy_id = None;
    for track in &tracks {
        let res = client
            .call::<AbxPrepare>(&AbxPrepareParams {
                track_id: track.track_id,
                profile: Some(chosen_profile.clone()),
                reference_profile: None,
                blind_mode: Some(AbxBlindMode::DoubleBlind),
                abxy_mode: None,
                trial_count: Some(6),
                reveal_each_trial: Some(false),
            })
            .await;
        match res {
            Ok(_) => {
                lossless_id = Some(track.track_id);
                // Cancel so we can keep probing if lossy_id hasn't been seen yet.
                if lossy_id.is_some() {
                    break;
                }
                client
                    .call::<AbxControl>(&abx_control_base(AbxAction::Close))
                    .await
                    .unwrap();
            }
            Err(ritornel_client::Error::Call(err)) if err.data.code == ErrorCode::Invalid => {
                lossy_id = Some(track.track_id);
            }
            Err(other) => panic!("unexpected abx.prepare error: {other}"),
        }
    }
    let lossless_id = lossless_id.expect("fixture album contains lossless FLAC tracks");
    assert!(
        lossy_id.is_some(),
        "fixture album's MP3-only track should be rejected for blind ABX"
    );

    // Prepare double-blind 6-trial session on the lossless track.
    let prep = client
        .call::<AbxPrepare>(&AbxPrepareParams {
            track_id: lossless_id,
            profile: Some(chosen_profile.clone()),
            reference_profile: None,
            blind_mode: Some(AbxBlindMode::DoubleBlind),
            abxy_mode: Some(true),
            trial_count: Some(6),
            reveal_each_trial: Some(false),
        })
        .await
        .unwrap();
    assert!(matches!(prep.phase, AbxPhase::Preparing | AbxPhase::Ready));

    let deadline = Instant::now() + WAIT;
    let ready = loop {
        let state = client.call::<AbxGet>(&NoParams {}).await.unwrap();
        match state.phase {
            AbxPhase::Ready if state.lossy_ready => break state,
            AbxPhase::Failed => panic!("ABX preparation failed: {:?}", state.error),
            _ => {
                assert!(Instant::now() < deadline, "timed out waiting for ABX ready");
                // sleep: polling server background encode/alignment readiness
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };

    assert_eq!(ready.profile.as_deref(), Some(chosen_profile.as_str()));
    assert!(ready.lossy_ready);
    assert_eq!(ready.blind_mode, AbxBlindMode::DoubleBlind);
    assert!(ready.abxy_mode);
    assert_eq!(ready.trial_count, 6);
    assert!(!ready.reveal_each_trial);
    assert!(ready.reveal.is_none());
    assert!(
        ready.spectrum.is_none(),
        "directional spectrum must stay hidden while Double-Blind is unrevealed"
    );
    assert_eq!(ready.waveform.len(), 200);
    assert_eq!(ready.diff_heatmap.len(), 200);
    assert!(ready.waveform.iter().any(|&v| v > 0));

    let dsp = ready.dsp.as_ref().expect("DSP report present when ready");
    assert_eq!(dsp.output_sample_rate_hz, 48_000);
    assert_eq!(dsp.output_channels, 2);
    assert!(dsp.lossy_size_bytes > 0);
    assert!(
        dsp.alignment_correlation > 0.85,
        "expected strong alignment correlation, got {}",
        dsp.alignment_correlation
    );

    // Exercise transport, switching, gap mode, loop region, seek, and volume.
    let state = client
        .call::<AbxControl>(&abx_control_base(AbxAction::Play))
        .await
        .unwrap();
    assert!(state.playing);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            slot: Some(AbxSlot::Y),
            ..abx_control_base(AbxAction::Switch)
        })
        .await
        .unwrap();
    assert_eq!(state.active_slot, AbxSlot::Y);
    assert!(state.trial_heard_y);

    // Difference monitor + boost work during pre-trial training.
    let state = client
        .call::<AbxControl>(&AbxControlParams {
            diff_boost: Some(true),
            ..abx_control_base(AbxAction::SetDiffBoost)
        })
        .await
        .unwrap();
    assert!(state.diff_boost);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            slot: Some(AbxSlot::Diff),
            ..abx_control_base(AbxAction::Switch)
        })
        .await
        .unwrap();
    assert_eq!(state.active_slot, AbxSlot::Diff);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            restart_on_switch: Some(true),
            ..abx_control_base(AbxAction::SetRestartOnSwitch)
        })
        .await
        .unwrap();
    assert!(state.restart_on_switch);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            slot: Some(AbxSlot::B),
            ..abx_control_base(AbxAction::Switch)
        })
        .await
        .unwrap();
    assert_eq!(state.active_slot, AbxSlot::B);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            switch_mode: Some(AbxSwitchMode::Gap),
            ..abx_control_base(AbxAction::SetSwitchMode)
        })
        .await
        .unwrap();
    assert_eq!(state.switch_mode, AbxSwitchMode::Gap);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            loop_from_position_ms: Some(100),
            loop_to_position_ms: Some(400),
            ..abx_control_base(AbxAction::SetLoop)
        })
        .await
        .unwrap();
    assert_eq!(state.loop_from_position_ms, Some(100));
    assert_eq!(state.loop_to_position_ms, Some(400));

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            position_ms: Some(150),
            ..abx_control_base(AbxAction::Seek)
        })
        .await
        .unwrap();
    assert!(state.position_ms >= 100);

    let state = client
        .call::<AbxControl>(&AbxControlParams {
            volume: Some(0.6),
            ..abx_control_base(AbxAction::SetVolume)
        })
        .await
        .unwrap();
    assert!((state.volume - 0.6).abs() < 0.02);

    // Hot-swap to a second bitrate on the same track: must stay Ready, keep
    // playing, preserve loop bounds & switch mode, and return instantly on
    // switching back to the cached first profile.
    if let Some(alt_profile) = initial
        .available_profiles
        .iter()
        .find(|p| p.available && p.profile != chosen_profile)
        .map(|p| p.profile.clone())
    {
        let switching = client
            .call::<AbxPrepare>(&AbxPrepareParams {
                track_id: lossless_id,
                profile: Some(alt_profile.clone()),
                reference_profile: None,
                blind_mode: None,
                abxy_mode: None,
                trial_count: None,
                reveal_each_trial: None,
            })
            .await
            .unwrap();
        assert_eq!(switching.phase, AbxPhase::Ready);
        assert!(switching.playing);
        assert_eq!(switching.loop_from_position_ms, Some(100));
        assert_eq!(switching.loop_to_position_ms, Some(400));
        assert_eq!(switching.switch_mode, AbxSwitchMode::Gap);

        let swap_deadline = Instant::now() + WAIT;
        let swapped = loop {
            let s = client.call::<AbxGet>(&NoParams {}).await.unwrap();
            if s.profile.as_deref() == Some(alt_profile.as_str()) && s.pending_profile.is_none() {
                break s;
            }
            assert!(
                Instant::now() < swap_deadline,
                "timed out waiting for hot-swap"
            );
            // sleep: polling server background hot-swap completion
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(swapped.playing);
        assert_eq!(swapped.loop_from_position_ms, Some(100));
        assert_eq!(swapped.loop_to_position_ms, Some(400));
        assert_eq!(swapped.switch_mode, AbxSwitchMode::Gap);

        // Switching back to the cached original profile must be immediate (0 pending).
        let instant = client
            .call::<AbxPrepare>(&AbxPrepareParams {
                track_id: lossless_id,
                profile: Some(chosen_profile.clone()),
                reference_profile: None,
                blind_mode: None,
                abxy_mode: None,
                trial_count: None,
                reveal_each_trial: None,
            })
            .await
            .unwrap();
        assert_eq!(instant.phase, AbxPhase::Ready);
        assert_eq!(instant.profile.as_deref(), Some(chosen_profile.as_str()));
        assert!(instant.pending_profile.is_none());
        assert!(instant.playing);
        assert_eq!(instant.loop_from_position_ms, Some(100));
        assert_eq!(instant.loop_to_position_ms, Some(400));

        // Codec-vs-codec shootout via SetReference (instant cache hit on alt_profile),
        // then restore Lossless Master reference.
        let shootout = client
            .call::<AbxControl>(&AbxControlParams {
                reference_profile: Some(alt_profile.clone()),
                ..abx_control_base(AbxAction::SetReference)
            })
            .await
            .unwrap();
        assert_eq!(
            shootout.reference_profile.as_deref(),
            Some(alt_profile.as_str())
        );
        let restored = client
            .call::<AbxControl>(&AbxControlParams {
                reference_profile: None,
                ..abx_control_base(AbxAction::SetReference)
            })
            .await
            .unwrap();
        assert!(restored.reference_profile.is_none());
    }

    // Exercise macOS CoreAudio AAC (`afconvert`) end-to-end when available.
    if initial
        .available_profiles
        .iter()
        .any(|p| p.profile == "aac-128" && p.available)
    {
        client
            .call::<AbxPrepare>(&AbxPrepareParams {
                track_id: lossless_id,
                profile: Some("aac-128".to_owned()),
                reference_profile: None,
                blind_mode: None,
                abxy_mode: None,
                trial_count: None,
                reveal_each_trial: None,
            })
            .await
            .unwrap();
        let aac_deadline = Instant::now() + WAIT;
        let aac_state = loop {
            let s = client.call::<AbxGet>(&NoParams {}).await.unwrap();
            if s.profile.as_deref() == Some("aac-128") && s.pending_profile.is_none() {
                break s;
            }
            assert!(
                Instant::now() < aac_deadline,
                "timed out waiting for CoreAudio AAC hot-swap"
            );
            // sleep: polling server background AAC encode/alignment completion
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let aac_dsp = aac_state.dsp.as_ref().expect("AAC DSP stats present");
        assert!(aac_dsp.lossy_size_bytes > 0);
        assert!(
            aac_dsp.alignment_correlation > 0.85,
            "expected strong AAC alignment correlation, got {}",
            aac_dsp.alignment_correlation
        );
        // Switch back to the original profile before running the blind trials.
        client
            .call::<AbxPrepare>(&AbxPrepareParams {
                track_id: lossless_id,
                profile: Some(chosen_profile.clone()),
                reference_profile: None,
                blind_mode: None,
                abxy_mode: None,
                trial_count: None,
                reveal_each_trial: None,
            })
            .await
            .unwrap();
    }

    // Cast 5 blind votes: server must NOT leak xWas, correct, or reveal.
    for i in 0..5 {
        let choice = if i % 2 == 0 {
            AbxChoice::A
        } else {
            AbxChoice::B
        };
        let state = client
            .call::<AbxControl>(&AbxControlParams {
                choice: Some(choice),
                ..abx_control_base(AbxAction::Vote)
            })
            .await
            .unwrap();
        assert_eq!(state.trials.len(), i + 1);
        assert!(state.reveal.is_none());
        for rec in &state.trials {
            assert!(
                rec.x_was.is_none() && rec.correct.is_none(),
                "strict blind mode must never reveal ground truth before completion"
            );
        }
    }

    // Difference monitor must be locked out mid-blind-test.
    let diff_mid = client
        .call::<AbxControl>(&AbxControlParams {
            slot: Some(AbxSlot::Diff),
            ..abx_control_base(AbxAction::Switch)
        })
        .await;
    assert!(matches!(
        diff_mid,
        Err(ritornel_client::Error::Call(err)) if err.data.code == ErrorCode::Conflict
    ));

    // Record double-blind preference before final vote.
    let state = client
        .call::<AbxControl>(&AbxControlParams {
            choice: Some(AbxChoice::A),
            ..abx_control_base(AbxAction::SetPreference)
        })
        .await
        .unwrap();
    assert_eq!(state.preference, Some(AbxChoice::A));

    // 6th vote completes the test and reveals results.
    let finished = client
        .call::<AbxControl>(&AbxControlParams {
            choice: Some(AbxChoice::B),
            ..abx_control_base(AbxAction::Vote)
        })
        .await
        .unwrap();
    assert_eq!(finished.trials.len(), 6);
    let reveal = finished.reveal.as_ref().expect("final vote reveals score");
    assert_eq!(reveal.total_count, 6);
    assert!(reveal.correct_count <= 6);
    assert!((0.0..=1.0).contains(&reveal.p_value));
    assert!(reveal.report_text.contains("BLAKE3:"));
    assert!(
        finished.spectrum.is_some(),
        "spectrum unlocks once the session is revealed"
    );
    assert_eq!(finished.session_results.len(), 1);
    assert_eq!(finished.session_results[0].profile, chosen_profile);
    let counted = finished
        .trials
        .iter()
        .filter(|t| t.correct == Some(true))
        .count() as u32;
    assert_eq!(counted, reveal.correct_count);
    assert!(
        finished
            .trials
            .iter()
            .all(|t| t.x_was.is_some() && t.correct.is_some())
    );

    // Reset into Classic + Reveal-each mode: trial 1 reveals immediately while
    // the session itself remains unrevealed.
    let reset = client
        .call::<AbxControl>(&AbxControlParams {
            blind_mode: Some(AbxBlindMode::Classic),
            trial_count: Some(8),
            reveal_each_trial: Some(true),
            ..abx_control_base(AbxAction::ResetTrials)
        })
        .await
        .unwrap();
    assert!(reset.trials.is_empty());
    assert!(reset.reveal.is_none());
    assert_eq!(reset.blind_mode, AbxBlindMode::Classic);
    assert_eq!(reset.trial_count, 8);
    assert!(reset.reveal_each_trial);

    let after_one = client
        .call::<AbxControl>(&AbxControlParams {
            choice: Some(AbxChoice::A),
            ..abx_control_base(AbxAction::Vote)
        })
        .await
        .unwrap();
    assert_eq!(after_one.trials.len(), 1);
    assert!(after_one.reveal.is_none());
    assert!(after_one.trials[0].x_was.is_some());
    assert!(after_one.trials[0].correct.is_some());

    // Close cleans up session back to Idle.
    let closed = client
        .call::<AbxControl>(&abx_control_base(AbxAction::Close))
        .await
        .unwrap();
    assert_eq!(closed.phase, AbxPhase::Idle);

    // Zero listening history contamination!
    let history = client
        .call::<HistoryRecent>(&HistoryRecentParams {
            limit: Some(20),
            before: None,
        })
        .await
        .unwrap();
    assert!(
        history.plays.is_empty(),
        "ABX sessions must never record plays or listening history"
    );
}
