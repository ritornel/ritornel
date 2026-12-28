//! `ritornel-server serve`: one run of the server, from taking the lock to
//! the clean stop. See "Process lifecycle" in docs/internals/server.md.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};

use ritornel_engine::{Clock, Entropy, OsEntropy, SystemClock, new_id};
use ritornel_playback::Output;
use tracing::{error, info};

use crate::cli::ServeArgs;
use crate::config::{self, Flags, Settings};
use crate::data_dir::{self, HeldDir};
use crate::{Bounds, Env, Error, Run, Server, logs, platform};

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
        rips_dir: args.rips_dir.clone(),
        name: args.name.clone(),
        cache_budget: args.cache_budget.clone(),
        volume_curve: args.volume_curve.clone(),
        transcode_workers: args.transcode_workers.clone(),
        transcode_cache_budget: args.transcode_cache_budget.clone(),
        transcode_profiles: args.transcode_profiles.clone(),
        no_watch: args.no_watch,
        no_lookups: args.no_lookups,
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

    let mut jobs = configured(&settings);
    jobs.boot_id = Some(boot_id);
    jobs.playback.output = match args.output.as_deref() {
        Some("default") => Some(Output::Default),
        Some("null") => Some(Output::Null { speed: 1 }),
        Some(_) => None,
        None => Output::has_device().then_some(Output::Default),
    };
    #[cfg(feature = "lastfm")]
    {
        jobs.lastfm.credentials = lastfm_credentials(env);
    }
    #[cfg(feature = "discogs")]
    {
        jobs.discogs = discogs(env, held.dir().root());
    }
    #[cfg(feature = "artist-pictures")]
    {
        let text = |name: &str| env(name).and_then(|value| value.into_string().ok());
        jobs.artist_keys = crate::ArtistKeys::find(text, held.dir().root());
    }
    jobs.credential_variables = crate::CredentialVariables::read(env);
    #[cfg(any(test, feature = "test-hooks"))]
    apply_test_hooks(&mut jobs, env);
    jobs.computer_name = jobs.computer_name.or_else(crate::platform::computer_name);
    let run = run(held, args, settings, clock, entropy, jobs, out);
    match &run {
        Ok(()) => info!("stopped"),
        Err(error) => error!(%error, "stopped on an error"),
    }
    run
}

/// A run as the settings have it. What only this process knows, such as where
/// it plays, is still to be filled in.
pub(crate) fn configured(settings: &Settings) -> Run {
    let mut run = Run {
        external_players: Some(settings.external_players.clone()),
        boot_id: None,
        watch: crate::WatchRun {
            on: !settings.no_watch,
            ..Default::default()
        },
        backup_dir: settings.backup_dir.clone(),
        keep_awake: true,
        name: settings.name.clone(),
        transcode: settings.transcode.clone(),
        cache_bytes: settings.cache_bytes,
        lookups: settings.lookups,
        identification: settings.identification.clone(),
        artwork: settings.artwork.clone(),
        musicbrainz: settings.musicbrainz.clone(),
        log_level: Some(settings.log_level),
        origins: settings.origins,
        #[cfg(feature = "discs")]
        ripping: settings.ripping.clone(),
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
        #[cfg(feature = "discs")]
        discs: Default::default(),
        scan: Default::default(),
        playback: Default::default(),
        lastfm: Default::default(),
        discogs: Default::default(),
        artist_keys: Default::default(),
        credential_variables: Default::default(),
        computer_name: None,
        #[cfg(any(test, feature = "test-hooks"))]
        audio_pace: None,
    };
    #[cfg(feature = "discs")]
    {
        run.discs.folder = settings.rips_dir.clone();
    }
    run.playback.volume_curve = settings.volume_curve;
    run.playback.media_session = !settings.no_media_session;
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
/// - `RITORNEL_TEST_COVERARTARCHIVE_URL` and `RITORNEL_TEST_ITUNES_URL`: loopback
///   addresses to ask for covers in place of the two services. Without its own
///   neither is asked.
/// - `RITORNEL_TEST_COMPUTER_NAME`: stands in for the machine's name, so
///   that a test need not know it.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn apply_test_hooks(run: &mut Run, env: Env<'_>) {
    let text = |name: &str| env(name).and_then(|value| value.into_string().ok());
    let number = |name: &str| text(name).and_then(|value| value.parse::<i64>().ok());
    if let Some(files) =
        number("RITORNEL_TEST_SCAN_BATCH_FILES").and_then(|n| usize::try_from(n).ok())
    {
        run.scan.batch_files = files;
    }
    run.scan.fail_after_step = number("RITORNEL_TEST_FAIL_AFTER_SCAN_STEP");
    if let Some(Output::Null { speed }) = &mut run.playback.output
        && let Some(n) =
            number("RITORNEL_TEST_NULL_OUTPUT_SPEED").and_then(|n| u32::try_from(n).ok())
    {
        *speed = n;
    }
    run.playback.fail_at_position_ms = number("RITORNEL_TEST_FAIL_AT_POSITION_MS");
    run.playback.fail_saves_after_ms = number("RITORNEL_TEST_FAIL_SAVES_AFTER_MS");
    run.playback.fail_after_ingest = env("RITORNEL_TEST_FAIL_AFTER_INGEST").is_some();
    run.lastfm.base_url = text("RITORNEL_TEST_LASTFM_URL");
    run.lastfm.chunk = number("RITORNEL_TEST_LASTFM_CHUNK").and_then(|n| u64::try_from(n).ok());
    run.lastfm.page_size = number("RITORNEL_TEST_LASTFM_PAGE").and_then(|n| u32::try_from(n).ok());
    run.lastfm.fail_after_batch =
        number("RITORNEL_TEST_FAIL_AFTER_IMPORT_BATCH").and_then(|n| u64::try_from(n).ok());
    run.artwork.coverartarchive_url = text("RITORNEL_TEST_COVERARTARCHIVE_URL");
    run.artwork.itunes_url = text("RITORNEL_TEST_ITUNES_URL");
    run.artwork.fanarttv_url = text("RITORNEL_TEST_FANARTTV_URL");
    run.artwork.theaudiodb_url = text("RITORNEL_TEST_THEAUDIODB_URL");
    run.artwork.wikimedia_url = text("RITORNEL_TEST_WIKIMEDIA_URL");
    run.computer_name = text("RITORNEL_TEST_COMPUTER_NAME");
    #[cfg(feature = "discs")]
    if let (Some(audio), Some(toc)) = (text("RITORNEL_TEST_DISC"), text("RITORNEL_TEST_DISC_TOC")) {
        let words = |text: String| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        run.discs.image = Some(crate::Image {
            audio: audio.into(),
            toc: words(toc).iter().filter_map(|n| n.parse().ok()).collect(),
            damage: text("RITORNEL_TEST_DISC_DAMAGE")
                .map(words)
                .unwrap_or_default(),
        });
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

/// How Discogs is reached: with the listener's token, from the environment or
/// from a file in the data directory.
#[cfg(feature = "discogs")]
pub(crate) fn discogs(env: Env<'_>, data_dir: &std::path::Path) -> crate::DiscogsRun {
    let env = |name: &str| env(name).and_then(|value| value.into_string().ok());
    let run = crate::DiscogsRun {
        #[cfg(any(test, feature = "test-hooks"))]
        base_url: env("RITORNEL_TEST_DISCOGS_URL"),
        ..Default::default()
    };
    run.found(env, data_dir)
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
