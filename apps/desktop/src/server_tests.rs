//! Real-server desktop integration tests.
//!
//! Launches a real `ritornel-server` binary pointed to by the test-only
//! `RITORNEL_TEST_SERVER_BIN` environment variable through `Link` and
//! `ritornel_client::launch::Launcher`, proving the owned readiness-pipe
//! launch path, WebSocket connection and subscriptions, `Link::restate`,
//! Settings/Wall/Player lifecycles, HTTP cover auth, targeted player
//! subscriptions, and reconnect recovery without linking server or engine
//! crates into the desktop workspace.

use std::cell::Cell;
use std::ffi::OsString;
use std::fmt::Debug;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Entity};
use ritornel_client::Error;
use ritornel_client::launch::{Launcher, Program, STOP_WAIT};
use ritornel_contract::methods::{LibraryCreate, PlaybackGet, PlaybackPlay, SourcesItems};
use ritornel_contract::{
    CONTRACT_VERSION, ErrorCode, Event, Id, LibraryCreateParams, PlaySource, PlaybackGetParams,
    PlaybackPlayParams, PlaybackStatus, ServerRole, SourcesItemsParams, Topic,
};

use crate::link::{Link, LinkEvent, State, Why};
use crate::net::{NoArt, rt};
use crate::notices::Notices;
use crate::player::Player;
use crate::settings::{Busy, Zones};
use crate::wall::Wall;

/// Test-only environment variable naming the built `ritornel-server` binary.
const TEST_SERVER_BIN_VAR: &str = "RITORNEL_TEST_SERVER_BIN";

/// Upper bound on waiting for real-server process launch, scans, and RPCs.
const REAL_SERVER_WAIT: Duration = Duration::from_secs(30);

#[allow(clippy::expect_used, reason = "test helper")]
pub(super) fn must<T, E: Debug>(result: Result<T, E>, context: &str) -> T {
    result.expect(context)
}

#[allow(clippy::expect_used, reason = "test helper")]
fn must_some<T>(value: Option<T>, context: &str) -> T {
    value.expect(context)
}

/// Resolves the test server executable from `RITORNEL_TEST_SERVER_BIN`.
/// Hard-fails whenever the variable is unset, empty, or does not name a file
/// so desktop real-server tests can never silently skip.
fn server_bin_from(value: Option<OsString>) -> Result<PathBuf, String> {
    let Some(raw) = value.filter(|val| !val.is_empty()) else {
        return Err(format!(
            "{TEST_SERVER_BIN_VAR} must be set to a built ritornel-server binary \
             (run `scripts/desktop.sh check` or `scripts/desktop.ps1 check`)"
        ));
    };
    let path = PathBuf::from(raw);
    if !path.is_file() {
        return Err(format!(
            "{TEST_SERVER_BIN_VAR} does not point to an existing file: {}",
            path.display()
        ));
    }
    Ok(path)
}

/// Builds a `Program` launching the real `ritornel-server` quietly on an
/// ephemeral loopback port with null audio output and no host media/volume
/// hooks.
pub(super) fn server_program() -> Result<Program, String> {
    let path = server_bin_from(std::env::var_os(TEST_SERVER_BIN_VAR))?;
    let mut program = Program::new(path);
    program.args = [
        "--listen",
        "127.0.0.1:0",
        "--output",
        "null",
        "--log-level",
        "warn",
    ]
    .map(OsString::from)
    .to_vec();
    program.env = vec![
        ("RITORNEL_NO_MEDIA_SESSION".into(), "1".into()),
        ("RITORNEL_NO_VOLUMES".into(), "1".into()),
    ];
    Ok(program)
}

/// Holds a temporary data directory and an owned `Launcher` so any child
/// `ritornel-server` is always stopped cleanly before the directory is removed
/// (including on test failure and on Windows file locks).
struct RealServerRig {
    launcher: Arc<Launcher>,
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl RealServerRig {
    fn new() -> Result<Self, String> {
        let program = server_program()?;
        let temp = tempfile::Builder::new()
            .prefix("ritornel-desktop-real-")
            .tempdir()
            .map_err(|err| format!("failed to create tempdir: {err}"))?;
        let root = temp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| temp.path().to_path_buf());
        let data_dir = root.join("data");
        let launcher = Arc::new(Launcher::new(data_dir, Some(program)));
        Ok(Self {
            launcher,
            root,
            _temp: temp,
        })
    }

    fn data_dir(&self) -> PathBuf {
        self.launcher.data_dir().to_path_buf()
    }

    fn link(&self, cx: &mut gpui::TestAppContext) -> Entity<Link> {
        let launcher = Arc::clone(&self.launcher);
        cx.update(|cx| crate::link::with_launcher(launcher, cx))
    }

    fn stop(&self) {
        let _ = self.launcher.shutdown(STOP_WAIT);
    }
}

impl Drop for RealServerRig {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn wait_until(
    cx: &mut gpui::TestAppContext,
    what: &str,
    mut ready: impl FnMut(&mut gpui::TestAppContext) -> bool,
) {
    let deadline = Instant::now() + REAL_SERVER_WAIT;
    loop {
        cx.run_until_parked();
        if ready(cx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for real-server desktop test condition: {what}"
        );
        // sleep: yield briefly between GPUI foreground polls while the real
        // server process and Tokio runtime make progress.
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Copies two tagged FLAC audio fixtures into `folder` so real server scans
/// populate artists, albums, and tracks for Wall and Settings queries.
fn copy_fixture_album(folder: &Path) -> Result<PathBuf, String> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
    let album_dir = folder.join("Tin Weather");
    std::fs::create_dir_all(&album_dir).map_err(|err| format!("create music dir: {err}"))?;
    for (dest, src) in [("01.flac", "a.flac"), ("02.flac", "b.flac")] {
        std::fs::copy(fixtures.join(src), album_dir.join(dest))
            .map_err(|err| format!("copy {src}: {err}"))?;
    }
    Ok(album_dir)
}

/// Writes a valid 10-second mono 16-bit PCM WAV track so playback tests stay
/// reliably in `Playing` state on slower runners without depending on ffmpeg.
fn write_tone_wav(folder: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|err| format!("create music dir: {err}"))?;
    let path = folder.join("01 Tone.wav");
    let rate: u32 = 8_000;
    let seconds: u32 = 10;
    let frames = rate * seconds;
    let data = frames * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    for part in [
        &b"RIFF"[..],
        &(36 + data).to_le_bytes(),
        b"WAVEfmt ",
        &16_u32.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &rate.to_le_bytes(),
        &(rate * 2).to_le_bytes(),
        &2_u16.to_le_bytes(),
        &16_u16.to_le_bytes(),
        b"data",
        &data.to_le_bytes(),
    ] {
        bytes.extend_from_slice(part);
    }
    for frame in 0..frames {
        let t = f64::from(frame) / f64::from(rate);
        let sample = (0.25 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let mut file =
        std::fs::File::create(&path).map_err(|err| format!("create wav fixture: {err}"))?;
    file.write_all(&bytes)
        .map_err(|err| format!("write wav fixture: {err}"))?;
    Ok(path)
}

fn key() -> Result<Id, String> {
    ritornel_client::idempotency_key().map_err(|err| format!("idempotency key: {err}"))
}

#[test]
fn missing_or_invalid_test_server_bin_hard_fails() {
    let missing = server_bin_from(None);
    assert!(missing.is_err());
    if let Err(msg) = missing {
        assert!(msg.contains(TEST_SERVER_BIN_VAR), "{msg}");
    }

    let empty = server_bin_from(Some(OsString::new()));
    assert!(empty.is_err());

    let bogus = server_bin_from(Some(OsString::from(
        "/nonexistent/ritornel-test-server-binary",
    )));
    assert!(bogus.is_err());
}

#[gpui::test]
fn link_launches_real_server_via_readiness_pipe_and_restates_on_library_create(
    cx: &mut gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    let rig = must(RealServerRig::new(), "real server rig setup");

    let connected = Rc::new(Cell::new(0usize));
    let restated = Rc::new(Cell::new(0usize));
    let connected_flag = Rc::clone(&connected);
    let restated_flag = Rc::clone(&restated);

    let link = rig.link(cx);
    let _sub = cx.update(|cx| {
        cx.subscribe(&link, move |_, event, _| match event {
            LinkEvent::Connected(_) => connected_flag.set(connected_flag.get() + 1),
            LinkEvent::Restated(_) => restated_flag.set(restated_flag.get() + 1),
            _ => {}
        })
    });

    wait_until(cx, "link connected to launched real server", |cx| {
        connected.get() == 1 && link.read_with(cx, |link, _| link.net().is_some())
    });

    let initial_net = must_some(
        link.read_with(cx, |link, _| {
            assert!(link.quitting_stops_the_server());
            link.net()
        }),
        "connected link holds Net",
    );
    assert_eq!(initial_net.role, ServerRole::Unassigned);
    assert!(!initial_net.holds);
    assert!(initial_net.reads_library);
    assert!(initial_net.changes_library);
    assert!(initial_net.manages_folders);
    assert_eq!(
        initial_net.versions.as_ref().map(|v| v.contract),
        Some(CONTRACT_VERSION)
    );

    let created = rt().block_on(async {
        let idempotency_key = key()?;
        initial_net
            .client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: idempotency_key.into(),
            })
            .await
            .map_err(|err| err.to_string())
    });
    assert!(created.is_ok(), "library.create failed: {created:?}");

    wait_until(cx, "link restated after library.create", |cx| {
        restated.get() >= 1
            && link.read_with(cx, |link, _| {
                link.net().is_some_and(|now| {
                    now.same_session(&initial_net)
                        && !Arc::ptr_eq(&now, &initial_net)
                        && now.role == ServerRole::Hub
                        && now.holds
                })
            })
    });

    // Drop held Net handles and stop the owned server cleanly.
    drop(initial_net);
    futures::executor::block_on(link.read_with(cx, |link, _| link.stop_started()));
    assert!(!rig.data_dir().join("server.json").exists());
}

#[gpui::test]
fn desktop_settings_wall_and_art_queries_run_against_real_server(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let rig = must(RealServerRig::new(), "real server rig setup");
    let music_root = rig.root.join("music");
    let album_dir = must(copy_fixture_album(&music_root), "copy audio fixtures");
    let mut cover_img = image::RgbImage::from_pixel(128, 128, image::Rgb([40, 140, 210]));
    cover_img.put_pixel(64, 64, image::Rgb([220, 180, 50]));
    let mut cover_bytes = Vec::new();
    must(
        cover_img.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut cover_bytes,
            90,
        )),
        "encode cover jpeg",
    );
    must(
        std::fs::write(album_dir.join("cover.jpg"), &cover_bytes),
        "write cover.jpg fixture",
    );

    let link = rig.link(cx);
    let model = cx.update(|cx| crate::settings::new_model(link.clone(), true, cx));
    let notices = cx.new(|_| Notices::default());
    let player = cx.new(|cx| Player::new(&link, notices, cx));
    let wall = cx.new(|cx| Wall::new(link.clone(), player.clone(), 1., cx));

    wait_until(
        cx,
        "settings initial reads on unassigned real server",
        |cx| {
            link.read_with(cx, |link, _| link.net().is_some())
                && model.read_with(cx, |m, _| {
                    m.status.is_some()
                        && m.sources == Some(Vec::new())
                        && m.zones == Zones::NoLibrary
                })
        },
    );

    let music_path = music_root.to_string_lossy().into_owned();
    let add_task = model.update(cx, |model, cx| model.add_folder(music_path, cx));
    let add_done = Arc::new(AtomicBool::new(false));
    let add_ok = Arc::new(AtomicBool::new(false));
    {
        let add_done = Arc::clone(&add_done);
        let add_ok = Arc::clone(&add_ok);
        cx.spawn(async move |_| {
            let ok = add_task.await;
            add_ok.store(ok, Ordering::SeqCst);
            add_done.store(true, Ordering::SeqCst);
        })
        .detach();
    }

    wait_until(
        cx,
        "settings add_folder created library and scanned",
        |cx| {
            add_done.load(Ordering::SeqCst)
                && model.read_with(cx, |m, _| {
                    !m.is_busy(Busy::Adding)
                        && m.sources.as_ref().is_some_and(|sources| sources.len() == 1)
                        && m.zones.is_loaded()
                })
        },
    );
    assert!(add_ok.load(Ordering::SeqCst));

    // Wall loads scanned rows once the library change event arrives.
    wait_until(cx, "wall opened list and loaded scanned rows", |cx| {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        wall.read_with(cx, |wall, _| {
            wall.is_open() && wall.row_total() >= 1 && wall.loaded_rows() >= 1
        })
    });

    // ArtHttp uses the real session's media token against `/v1/images/{id}/{size}`.
    let net = must_some(
        link.read_with(cx, |link, _| link.net()),
        "connected link holds Net",
    );
    let missing_art = rt().block_on(net.art.get(Id::from_bytes([0xAB; 16]), 256));
    assert_eq!(missing_art, Err(NoArt::Missing));

    // Fetch the scanned album's real image_id and exercise DockIcon's full
    // async HTTP fetch, render, pause retention, restore, and mid-fetch cancel.
    let art_id = must_some(
        rt().block_on(async {
            let list = net
                .client
                .call::<ritornel_contract::methods::AlbumsList>(
                    &ritornel_contract::ListParams::default(),
                )
                .await
                .ok()?;
            list.items.into_iter().find_map(|r| r.image_id)
        }),
        "scanned Tin Weather release carries cover.jpg image_id",
    );
    let icon_events = Rc::new(std::cell::RefCell::new(Vec::<Option<(u32, u32)>>::new()));
    let seen_icons = Rc::clone(&icon_events);
    cx.update(|cx| {
        crate::dock::observe_icon_with(
            &link,
            &player,
            move |pixels| {
                seen_icons
                    .borrow_mut()
                    .push(pixels.map(|p| (p.width, p.height)));
            },
            cx,
        );
    });
    let emit_cover_state = |rev: u64, status: &str, cx: &mut gpui::TestAppContext| {
        let state: ritornel_contract::PlaybackState = serde_json::from_value(serde_json::json!({
            "revision": rev,
            "status": status,
            "positionMs": 0,
            "durationMs": 180_000,
            "volume": 1.0,
            "muted": false,
            "shuffle": false,
            "repeat": "off",
            "queueRevision": 1,
            "queueLength": 1,
            "entryId": ritornel_contract::QueueEntryId::from(Id::from_bytes([0x41; 16])),
            "output": {"name": "null", "mode": "shared", "sampleRateHz": 44100, "channels": 2},
            "track": {
                "trackId": ritornel_contract::TrackId::from(Id::from_bytes([0x42; 16])),
                "recordingId": ritornel_contract::RecordingId::from(Id::from_bytes([0x43; 16])),
                "title": "Cover Test",
                "artist": "Tin Weather",
                "album": "Tin Weather",
                "imageId": art_id,
                "loved": false
            }
        }))
        .unwrap_or_else(|err| unreachable!("valid playback state: {err}"));
        link.update(cx, |_, cx| {
            cx.emit(LinkEvent::Server(Event::Playback(Box::new(
                ritornel_contract::PlaybackEvent {
                    player_id: None,
                    state,
                },
            ))));
        });
        cx.run_until_parked();
    };
    emit_cover_state(100, "playing", cx);
    assert!(icon_events.borrow().is_empty());
    cx.update(|cx| crate::remember::set_dock_cover(true, cx));
    wait_until(
        cx,
        "Dock cover fetched and rendered from real server",
        |_| icon_events.borrow().as_slice() == [Some((512, 512))],
    );
    emit_cover_state(101, "paused", cx);
    assert_eq!(icon_events.borrow().as_slice(), [Some((512, 512))]);
    cx.update(|cx| crate::remember::set_dock_cover(false, cx));
    cx.run_until_parked();
    assert_eq!(icon_events.borrow().as_slice(), [Some((512, 512)), None]);
    // Enable and immediately disable before async fetch completes: no stale cover applied.
    cx.update(|cx| {
        crate::remember::set_dock_cover(true, cx);
        crate::remember::set_dock_cover(false, cx);
    });
    cx.run_until_parked();
    assert_eq!(icon_events.borrow().as_slice(), [Some((512, 512)), None]);

    drop(net);
    futures::executor::block_on(link.read_with(cx, |link, _| link.stop_started()));
}

#[gpui::test]
fn link_recovers_when_real_server_restarts(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let mut owner = must(RealServerRig::new(), "real server rig setup");
    let data_dir = owner.data_dir();

    // Start the real server via the first launcher before attaching `Link`.
    must(
        rt().block_on(owner.launcher.find_or_start()),
        "initial server launch",
    );

    let connected = Rc::new(Cell::new(0usize));
    let away = Rc::new(Cell::new(0usize));
    let connected_flag = Rc::clone(&connected);
    let away_flag = Rc::clone(&away);

    let attach_launcher = Arc::new(Launcher::new(data_dir, None));
    let link = cx.update(|cx| crate::link::with_launcher(attach_launcher, cx));
    let _sub = cx.update(|cx| {
        cx.subscribe(&link, move |_, event, _| match event {
            LinkEvent::Connected(_) => connected_flag.set(connected_flag.get() + 1),
            LinkEvent::Away => away_flag.set(away_flag.get() + 1),
            _ => {}
        })
    });

    wait_until(cx, "link attached to existing real server", |cx| {
        connected.get() == 1 && link.read_with(cx, |link, _| link.net().is_some())
    });
    let first_net = must_some(
        link.read_with(cx, |link, _| {
            assert!(!link.quitting_stops_the_server());
            link.net()
        }),
        "attached link holds Net",
    );

    // Stop the real server: Link observes the real socket close and goes Away.
    owner.stop();
    wait_until(cx, "link observed real server shutdown", |cx| {
        away.get() >= 1
            && link.read_with(cx, |link, _| {
                matches!(
                    link.state,
                    State::Away {
                        why: Why::NotRunning | Why::Lost,
                        ..
                    }
                )
            })
    });

    // A fresh launcher starts the next server in the same data directory.
    let program = must(server_program(), "test server binary");
    owner.launcher = Arc::new(Launcher::new(owner.data_dir(), Some(program)));
    must(
        rt().block_on(owner.launcher.find_or_start()),
        "server restart",
    );
    link.update(cx, |link, cx| link.look_again(cx));

    wait_until(cx, "link reconnected to restarted real server", |cx| {
        connected.get() == 2
            && link.read_with(cx, |link, _| {
                link.net().is_some_and(|now| !now.same_session(&first_net))
            })
    });

    drop(first_net);
    owner.stop();
}

/// A launch that failed is not tried again until "Look again", while the
/// link keeps finding: a server started apart from it is still found. The
/// server that fails is a shell script that counts its starts.
#[cfg(unix)]
#[gpui::test]
fn failed_launch_waits_for_look_again_while_finding_continues(cx: &mut gpui::TestAppContext) {
    use std::os::unix::fs::PermissionsExt;

    cx.executor().allow_parking();
    let owner = must(RealServerRig::new(), "real server rig setup");
    let (script, starts) = (owner.root.join("failing-server"), owner.root.join("starts"));
    let text =
        "#!/bin/sh\necho start >> \"$STARTS\"\necho 'ritornel-server: no luck' >&2\nexit 1\n";
    must(std::fs::write(&script, text), "write the failing server");
    let runnable = std::fs::Permissions::from_mode(0o755);
    must(
        std::fs::set_permissions(&script, runnable),
        "make it runnable",
    );
    let mut failing = Program::new(&script);
    failing.env = vec![("STARTS".into(), starts.clone().into_os_string())];
    let launcher = Arc::new(Launcher::new(owner.data_dir(), Some(failing)));
    let started = || std::fs::read_to_string(&starts).map_or(0, |text| text.lines().count());

    let away = Rc::new(Cell::new(0usize));
    let away_flag = Rc::clone(&away);
    let link = cx.update(|cx| crate::link::with_launcher(launcher, cx));
    let _sub = cx.update(|cx| {
        cx.subscribe(&link, move |_, event, _| {
            if matches!(event, LinkEvent::Away) {
                away_flag.set(away_flag.get() + 1);
            }
        })
    });
    let looks_after = |cx: &mut gpui::TestAppContext, seen: usize| {
        wait_until(cx, "the link looked again after a failed launch", |cx| {
            cx.executor().advance_clock(Duration::from_secs(2));
            away.get() >= seen + 4
        });
    };

    looks_after(cx, 0);
    assert_eq!(started(), 1);
    let says_why = |link: &Link| {
        matches!(&link.state, State::Away { why: Why::Failed, message: Some(said), .. }
            if said.contains("no luck"))
    };
    assert!(link.read_with(cx, |link, _| says_why(link)));

    // A server started by hand takes the lock, says it is preparing, and
    // ends before it listens: the failure is said again, with "Look
    // again", and the end of preparing starts nothing.
    let data = owner.data_dir();
    must(std::fs::create_dir_all(&data), "make the data directory");
    let lock = data.join(ritornel_contract::local::SERVER_LOCK);
    must(std::fs::write(&lock, "4313\n"), "write the lock");
    let held = must(std::fs::File::open(&lock), "open the lock");
    // The link keeps probing with a shared lock. As a server would,
    // wait for that probe to release it before announcing preparation.
    wait_until(cx, "hold the server lock", |_| match held.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => false,
        result => {
            must(result, "hold the lock");
            true
        }
    });
    let preparing = data.join(ritornel_contract::local::PREPARING_JSON);
    let step = r#"{"pid":4313,"step":"backup"}"#;
    must(std::fs::write(&preparing, step), "say it is preparing");
    wait_until(cx, "the link saw the server start", |cx| {
        cx.executor().advance_clock(Duration::from_secs(2));
        link.read_with(cx, |link, _| {
            link.preparing.is_some()
                && matches!(
                    link.state,
                    State::Away {
                        why: Why::Starting,
                        ..
                    }
                )
        })
    });
    must(std::fs::remove_file(&preparing), "stop preparing");
    drop(held);
    let seen = away.get();
    looks_after(cx, seen);
    assert!(link.read_with(cx, |link, _| link.preparing.is_none() && says_why(link)));
    assert_eq!(started(), 1);

    let seen = away.get();
    link.update(cx, |link, cx| link.look_again(cx));
    looks_after(cx, seen);
    assert_eq!(started(), 2);
    assert!(link.read_with(cx, |link, _| says_why(link)));

    must(
        rt().block_on(owner.launcher.find_or_start()),
        "start a server apart",
    );
    wait_until(cx, "the link found the server started apart", |cx| {
        cx.executor().advance_clock(Duration::from_secs(2));
        link.read_with(cx, |link, _| link.net().is_some())
    });
    assert_eq!(started(), 2);
    owner.stop();
}

#[gpui::test]
fn real_server_player_retarget_and_playback_lifecycle(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let rig = must(RealServerRig::new(), "real server rig setup");
    let music_root = rig.root.join("music");
    let album_dir = music_root.join("Playback Artist").join("Playback Album");
    must(write_tone_wav(&album_dir), "write wav fixture");

    let scan_ended = Rc::new(Cell::new(false));
    let scan_ended_flag = Rc::clone(&scan_ended);
    let link = rig.link(cx);
    let _sub = cx.update(|cx| {
        cx.subscribe(&link, move |_, event, _| {
            if let LinkEvent::Server(Event::Jobs(ev)) = event
                && ev.job.state.ended()
            {
                scan_ended_flag.set(true);
            }
        })
    });

    let notices = cx.new(|_| Notices::default());
    let player = cx.new(|cx| Player::new(&link, notices, cx));

    wait_until(cx, "link connected and player read initial state", |cx| {
        link.read_with(cx, |link, _| link.net().is_some())
            && player.read_with(cx, |p, _| p.state.is_some())
    });

    let model = cx.update(|cx| crate::settings::new_model(link.clone(), true, cx));
    let music_path = music_root.to_string_lossy().into_owned();
    let add_task = model.update(cx, |model, cx| model.add_folder(music_path, cx));
    let add_done = Arc::new(AtomicBool::new(false));
    let add_ok = Arc::new(AtomicBool::new(false));
    {
        let add_done = Arc::clone(&add_done);
        let add_ok = Arc::clone(&add_ok);
        cx.spawn(async move |_| {
            let ok = add_task.await;
            add_ok.store(ok, Ordering::SeqCst);
            add_done.store(true, Ordering::SeqCst);
        })
        .detach();
    }
    wait_until(cx, "scan completed for playback test", |cx| {
        add_done.load(Ordering::SeqCst)
            && scan_ended.get()
            && link.read_with(cx, |link, _| link.net().is_some_and(|net| net.holds))
    });
    assert!(add_ok.load(Ordering::SeqCst));

    let net = must_some(
        link.read_with(cx, |link, _| link.net()),
        "connected link holds Net",
    );

    // Exercise desktop `Player::retarget` -> `follow_places` -> `subscribe_player`
    // and `unsubscribe_player` on a distinct remote player ID so the local
    // server's own `player: None` subscriptions stay intact.
    let remote_player = Id::from_bytes([0x99; 16]);
    player.update(cx, |p, cx| p.retarget(Some(remote_player), cx));
    wait_until(cx, "player retargeted to remote_player", |cx| {
        player.read_with(cx, |p, _| p.target() == Some(remote_player))
    });
    player.update(cx, |p, cx| p.retarget(None, cx));
    wait_until(cx, "player returned to local target", |cx| {
        player.read_with(cx, |p, _| p.target().is_none() && p.state.is_some())
    });

    // Verify invalid non-per-player targeted subscription is refused cleanly,
    // then start playback on the real null output and verify `Player` observes it.
    let status: Result<PlaybackStatus, String> = rt().block_on(async {
        let bad = net
            .client
            .subscribe_player(remote_player, &[Topic::Servers])
            .await;
        assert!(
            matches!(bad, Err(Error::Call(ref rpc)) if rpc.data.code == ErrorCode::Invalid),
            "expected Invalid refusal for non-per-player topic, got {bad:?}"
        );

        let tracks = net
            .client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: album_dir.to_string_lossy().into_owned(),
            })
            .await
            .map_err(|err| format!("sources.items: {err}"))?
            .tracks;
        assert!(!tracks.is_empty(), "scanned wav track missing");

        net.client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: (key()?).into(),
                source: PlaySource::Tracks {
                    track_ids: tracks.iter().map(|t| t.track_id).collect(),
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .map_err(|err| format!("playback.play: {err}"))?;

        let state = net
            .client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .map_err(|err| format!("playback.get: {err}"))?;
        Ok(state.status)
    });
    let initial_status = must(status, "real-server playback start");
    assert!(
        matches!(
            initial_status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        ),
        "unexpected status after playback.play: {initial_status:?}"
    );

    wait_until(cx, "desktop Player observed live Playing state", |cx| {
        player.read_with(cx, |p, _| {
            p.state
                .as_ref()
                .is_some_and(|s| s.status == PlaybackStatus::Playing)
        })
    });

    // Exercise Dock menu state and actions against the live server: Pause,
    // stale Pause rejection, Resume, and setting/clearing the track's rating
    // through Player::rate.
    let dock_state = player.read_with(cx, |p, _| crate::dock::DockState::from_player(p));
    let entry = must_some(dock_state.entry, "live playing track carries entry_id");
    assert!(dock_state.playing && dock_state.reachable);
    let recording = must_some(
        dock_state.track.as_ref().and_then(|t| t.recording),
        "live playing track carries recording_id",
    );
    let (items, actions) = crate::dock::build_menu(&dock_state);
    assert!(
        items.iter().any(|item| matches!(
            item,
            crate::platform::MenuItem::Action {
                title,
                enabled: true,
                ..
            } if title == "Pause"
        )),
        "playing Dock menu should offer Pause: {items:?}"
    );
    let pause_action =
        must_some(
            actions.iter().flatten().copied().find(
                |a| matches!(a, crate::dock::DockAction::Pause { entry: e, .. } if *e == entry),
            ),
            "Pause action captured for playing entry",
        );
    assert!(cx.update(|cx| crate::dock::apply_action(pause_action, &player, cx)));
    wait_until(cx, "Dock Pause paused real server playback", |cx| {
        player.read_with(cx, |p, _| {
            p.state
                .as_ref()
                .is_some_and(|s| s.status == PlaybackStatus::Paused)
        })
    });
    // Repeating the stale Pause action once paused must not resume playback.
    assert!(!cx.update(|cx| crate::dock::apply_action(pause_action, &player, cx)));
    let paused_state = player.read_with(cx, |p, _| crate::dock::DockState::from_player(p));
    let (_, paused_actions) = crate::dock::build_menu(&paused_state);
    let play_action =
        must_some(
            paused_actions.iter().flatten().copied().find(
                |a| matches!(a, crate::dock::DockAction::Play { entry: e, .. } if *e == entry),
            ),
            "Play action captured for paused entry",
        );
    assert!(cx.update(|cx| crate::dock::apply_action(play_action, &player, cx)));
    wait_until(cx, "Dock Play resumed real server playback", |cx| {
        player.read_with(cx, |p, _| {
            p.state
                .as_ref()
                .is_some_and(|s| s.status == PlaybackStatus::Playing)
        })
    });
    assert!(cx.update(|cx| {
        crate::dock::apply_action(
            crate::dock::DockAction::Rate {
                recording,
                rating: Some(80),
            },
            &player,
            cx,
        )
    }));
    wait_until(cx, "Dock rating 80 persisted on real server", |_| {
        rt().block_on(
            net.client
                .call::<PlaybackGet>(&PlaybackGetParams::default()),
        )
        .ok()
        .and_then(|s| s.track)
        .is_some_and(|t| t.recording_id == Some(recording.into()) && t.rating == Some(80))
    });
    assert!(cx.update(|cx| {
        crate::dock::apply_action(
            crate::dock::DockAction::Rate {
                recording,
                rating: None,
            },
            &player,
            cx,
        )
    }));
    wait_until(cx, "Dock rating cleared on real server", |_| {
        rt().block_on(
            net.client
                .call::<PlaybackGet>(&PlaybackGetParams::default()),
        )
        .ok()
        .and_then(|s| s.track)
        .is_some_and(|t| t.recording_id == Some(recording.into()) && t.rating.is_none())
    });

    drop(net);
    futures::executor::block_on(link.read_with(cx, |link, _| link.stop_started()));
}
