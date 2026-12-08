//! `ritornel-server serve`: one run of the server, from taking the lock to
//! the clean stop. See "Process lifecycle" in docs/internals/server.md.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};

use ritornel_engine::{Clock, Entropy, OsEntropy, ScanSettings, SystemClock, new_id};
use ritornel_playback::Output;
use tracing::{error, info};

use crate::cli::ServeArgs;
use crate::config::{self, Flags, Settings};
use crate::data_dir::{self, HeldDir};
use crate::{Bounds, Env, Error, PlaybackRun, Run, Server, logs, platform};

/// Why a run is stopping.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Stop {
    /// What the system sent to ask the server to stop, by the name it is
    /// logged with: `SIGTERM`, or on Windows `asked to close` for a polite
    /// `taskkill /PID` (`platform::watch_signals`).
    Signal(&'static str),
    OwnerGone,
}

impl Stop {
    fn as_str(self) -> &'static str {
        match self {
            Self::Signal(name) => name,
            Self::OwnerGone => "standard input closed",
        }
    }
}

/// Runs the server until it is asked to stop. It writes one line to `out`
/// when it is ready, and nothing else.
///
/// It must be called on the main thread and it blocks that thread. Async
/// work runs on the runtime's own threads.
pub(crate) fn serve(args: &ServeArgs, env: Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let root = data_dir::resolve(args.data_dir.as_deref(), env)?;
    // From here to the end of the run, this is the only server on the
    // directory.
    let held = HeldDir::take(root)?;

    let flags = Flags {
        log_level: args.log_level.clone(),
        listen: args.listen.clone(),
        backup_dir: args.backup_dir.clone(),
        name: args.name.clone(),
        cache_size: args.cache_size.clone(),
        volume_curve: args.volume_curve.clone(),
        transcode_workers: args.transcode_workers.clone(),
        transcode_cache_size: args.transcode_cache_size.clone(),
        transcode_profiles: args.transcode_profiles.clone(),
        no_volumes: args.no_volumes,
        no_media_session: args.no_media_session,
    };
    let settings = config::load(held.dir().root(), &flags, env)?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let entropy: Arc<dyn Entropy> = Arc::new(OsEntropy);
    let boot_id = new_id(clock.now_ms(), &*entropy)?;
    logs::init(
        &held.dir().logs(),
        boot_id,
        settings.log_level,
        Arc::clone(&clock),
    )?;
    info!(
        version = env!("RITORNEL_VERSION_DISPLAY"),
        pid = std::process::id(),
        data_dir = %held.dir().root().display(),
        owned = args.owned,
        "starting"
    );

    let hooks = TestHooks::read(env);
    let jobs = Run {
        external_players: Some(settings.external_players.clone()),
        boot_id: Some(boot_id),
        scan: hooks.scan(),
        playback: playback(args.output.as_deref(), &settings, &hooks),
        lastfm: crate::LastfmRun {
            #[cfg(feature = "lastfm")]
            credentials: lastfm_credentials(env),
            base_url: hooks.lastfm_url,
            chunk: hooks.lastfm_chunk,
            page_size: hooks.lastfm_page,
            fail_after_batch: hooks.fail_after_import_batch,
        },
        musicbrainz_url: hooks.musicbrainz_url,
        watch: crate::WatchRun::on(),
        backup_dir: settings.backup_dir.clone(),
        keep_awake: true,
        computer_name: hooks.computer_name.or_else(crate::platform::computer_name),
        name: settings.name.clone(),
        transcode: settings.transcode.clone(),
        cache_bytes: settings.cache_bytes,
        audio_pace: None,
        log_level: Some(settings.log_level),
        origins: settings.origins,
        #[cfg(feature = "portable-sync")]
        devices: crate::DevicesRun {
            // `--no-volumes` leaves the machine's own players and cards out.
            host: (!settings.no_volumes)
                .then(|| Arc::new(crate::SystemVolumes) as Arc<dyn crate::VolumeHost>),
            #[cfg(feature = "mtp")]
            mtp: (!settings.no_volumes)
                .then(|| Arc::new(crate::SystemMtp) as Arc<dyn crate::MtpHost>),
            ..crate::DevicesRun::default()
        },
    };
    let run = run(held, args, settings, clock, entropy, jobs, out);
    match &run {
        Ok(()) => info!("stopped"),
        Err(error) => error!(%error, "stopped on an error"),
    }
    run
}

/// The part of a run that is logged: everything after the lock is held and
/// the log is open.
fn run(
    held: HeldDir,
    args: &ServeArgs,
    settings: Settings,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    jobs: Run,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("ritornel-async")
        .enable_all()
        .build()
        .map_err(Error::Runtime)?;
    let (stop, stopped) = mpsc::channel();
    // On Windows this holds the hidden window that hears the session end,
    // for the whole run.
    let signals = platform::watch_signals(&runtime, &stop).map_err(Error::Runtime)?;
    if args.owned {
        watch_stdin(stop.clone()).map_err(Error::Runtime)?;
    }

    #[cfg(feature = "media-session")]
    let media_session = jobs.playback.media_session;
    // Everything that can stop the server is being watched, so it may
    // start, and tell a client or a launcher where it is.
    let server = runtime.block_on(Server::start_run(
        held,
        settings.listen,
        clock,
        entropy,
        Bounds::default(),
        jobs,
    ))?;
    #[cfg(feature = "invent")]
    if let Some(per_second) = args.invent_churn {
        server.invent_churn(per_second)?;
    }
    #[cfg(feature = "media-session")]
    if media_session {
        server.start_media_session(runtime.handle())?;
    }
    #[cfg(feature = "transcode")]
    let encoders = server
        .encoders()
        .iter()
        .map(|id| format!("{} {}", id.family, id.version))
        .collect::<Vec<_>>()
        .join(", ");
    #[cfg(not(feature = "transcode"))]
    let encoders = String::new();
    info!(
        server_id = %server.server_id(),
        name = %server.name(),
        encoders,
        volume_curve = settings.volume_curve.as_str(),
        "ready"
    );
    let ready = writeln!(
        out,
        "{} pid={} server_id={}",
        ritornel_contract::local::READY,
        std::process::id(),
        server.server_id()
    )
    .and_then(|()| out.flush())
    .map_err(Error::Output);

    // The main thread waits here. On macOS it blocks in the platform run
    // loop, which the media keys need, and stopping stops that loop. `stop`
    // is still in scope, so the channel cannot close under the wait.
    if ready.is_ok() {
        let reason = platform::wait(stopped);
        info!(
            reason = reason.map_or("nothing left to wait for", Stop::as_str),
            "stopping"
        );
    }

    let stopped = runtime.block_on(server.stop());
    runtime.shutdown_background();
    // A session that is ending waits for this before it ends the process.
    signals.stopped();
    ready.and(stopped)
}

/// What the tests reach into a run with: the `RITORNEL_TEST_*`
/// environment variables. None is a setting, and none is in the help. Only
/// a build with the `test-hooks` feature reads them, and no shipped build
/// has it, so a shipped binary holds neither their names nor the fail
/// points they set.
///
/// - `RITORNEL_TEST_SCAN_BATCH_FILES`: files to a scan's step, so that a
///   scan of a few fixtures has steps to be cut off between.
/// - `RITORNEL_TEST_FAIL_AFTER_SCAN_STEP`: the server aborts straight after
///   the library commit of that step of a scan, before the step's
///   checkpoint is saved, as a crash there would.
/// - `RITORNEL_TEST_NULL_OUTPUT_SPEED`: how many times faster than real
///   time the null output plays.
/// - `RITORNEL_TEST_FAIL_AT_POSITION_MS`: the server aborts once the track
///   playing passes this position, with its listen open and its last
///   checkpoint saved, as a crash there would.
/// - `RITORNEL_TEST_FAIL_SAVES_AFTER_MS`: the player's saves fail once the
///   track playing passes this position.
/// - `RITORNEL_TEST_FAIL_AFTER_INGEST`: the server aborts once the library
///   has taken a listen in and before `server.db` lets it go.
/// - `RITORNEL_TEST_LASTFM_URL`: a loopback address to send every Last.fm
///   request to, with no pause between them. `scrobl` refuses any other.
/// - `RITORNEL_TEST_LASTFM_CHUNK` and `RITORNEL_TEST_LASTFM_PAGE`: the most
///   scrobbles to a span, and rows to a page, so that a small history is
///   read in several batches.
/// - `RITORNEL_TEST_FAIL_AFTER_IMPORT_BATCH`: the server aborts straight
///   after the library commits that many batches of a Last.fm sync, as a
///   crash there would.
/// - `RITORNEL_TEST_MUSICBRAINZ_URL`: a loopback address to send every
///   MusicBrainz request to, with no pause between them.
/// - `RITORNEL_TEST_COMPUTER_NAME`: stands in for the machine's name, so
///   that a test need not know it.
#[derive(Debug, Default)]
struct TestHooks {
    scan_batch_files: Option<usize>,
    fail_after_scan_step: Option<i64>,
    null_output_speed: Option<u32>,
    fail_at_position_ms: Option<i64>,
    #[cfg(any(test, feature = "test-hooks"))]
    fail_saves_after_ms: Option<i64>,
    fail_after_ingest: bool,
    lastfm_url: Option<String>,
    lastfm_chunk: Option<u64>,
    lastfm_page: Option<u32>,
    fail_after_import_batch: Option<u64>,
    musicbrainz_url: Option<String>,
    computer_name: Option<String>,
}

impl TestHooks {
    #[cfg(any(test, feature = "test-hooks"))]
    fn read(env: Env<'_>) -> Self {
        let text = |name: &str| env(name).and_then(|value| value.into_string().ok());
        let number = |name: &str| text(name).and_then(|value| value.parse::<i64>().ok());
        let unsigned = |name: &str| number(name).and_then(|value| u64::try_from(value).ok());
        Self {
            scan_batch_files: number("RITORNEL_TEST_SCAN_BATCH_FILES")
                .and_then(|files| usize::try_from(files).ok()),
            fail_after_scan_step: number("RITORNEL_TEST_FAIL_AFTER_SCAN_STEP"),
            null_output_speed: number("RITORNEL_TEST_NULL_OUTPUT_SPEED")
                .and_then(|speed| u32::try_from(speed).ok()),
            fail_at_position_ms: number("RITORNEL_TEST_FAIL_AT_POSITION_MS"),
            fail_saves_after_ms: number("RITORNEL_TEST_FAIL_SAVES_AFTER_MS"),
            fail_after_ingest: env("RITORNEL_TEST_FAIL_AFTER_INGEST").is_some(),
            lastfm_url: text("RITORNEL_TEST_LASTFM_URL"),
            lastfm_chunk: unsigned("RITORNEL_TEST_LASTFM_CHUNK"),
            lastfm_page: number("RITORNEL_TEST_LASTFM_PAGE")
                .and_then(|page| u32::try_from(page).ok()),
            fail_after_import_batch: unsigned("RITORNEL_TEST_FAIL_AFTER_IMPORT_BATCH"),
            musicbrainz_url: text("RITORNEL_TEST_MUSICBRAINZ_URL"),
            computer_name: text("RITORNEL_TEST_COMPUTER_NAME"),
        }
    }

    #[cfg(not(any(test, feature = "test-hooks")))]
    fn read(_: Env<'_>) -> Self {
        Self::default()
    }

    /// How a scan runs.
    fn scan(&self) -> ScanSettings {
        let mut scan = ScanSettings::default();
        if let Some(files) = self.scan_batch_files {
            scan.batch_files = files;
        }
        scan.fail_after_step = self.fail_after_scan_step;
        scan
    }
}

/// How this run plays: the output `--output` names, and whether the player
/// is shown in the system's media session (`--no-media-session`).
fn playback(output: Option<&str>, settings: &Settings, hooks: &TestHooks) -> PlaybackRun {
    let output = match output {
        Some("default") => Some(Output::Default),
        Some("null") => Some(Output::Null {
            speed: hooks.null_output_speed.unwrap_or(1),
        }),
        Some(_) => None,
        None => Output::has_device().then_some(Output::Default),
    };
    PlaybackRun {
        output,
        volume_curve: settings.volume_curve,
        opener: None,
        fail_at_position_ms: hooks.fail_at_position_ms,
        #[cfg(any(test, feature = "test-hooks"))]
        fail_saves_after_ms: hooks.fail_saves_after_ms,
        fail_after_ingest: hooks.fail_after_ingest,
        media_session: !settings.no_media_session,
    }
}

/// The Last.fm API key and secret, read from the environment as
/// `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET` or else as
/// `scrobl`'s own tool reads them. With neither, they are read from a file
/// in the data directory.
#[cfg(feature = "lastfm")]
fn lastfm_credentials(env: Env<'_>) -> Option<ritornel_lastfm::ApiCredentials> {
    ritornel_lastfm::ApiCredentials::from_env(|name| {
        env(name).and_then(|value| value.into_string().ok())
    })
}

/// Sends a stop when standard input reaches its end: the program that
/// started this server held the other end of that pipe and has let go of
/// it, or died. See "Owned and detached launches" in docs/internals/server.md.
///
/// A blocking read cannot be cancelled, so it has a thread of its own, which
/// ends with the process.
fn watch_stdin(stop: Sender<Stop>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("owner pipe".to_owned())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut ignored = [0; 64];
            loop {
                match stdin.read(&mut ignored) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = stop.send(Stop::OwnerGone);
        })
        .map(|_| ())
}
