//! A running server: `server.db` open, and `library.db` on a hub, the
//! listener serving, and `server.json` saying where. `ritornel-server serve` runs one, and so
//! does a contract test, inside its own process.

use std::net::SocketAddr;
use std::sync::Arc;

#[cfg(any(test, feature = "test-hooks"))]
use ritornel_contract::PermissionSet;
use ritornel_contract::local::PreparingPhase;
use ritornel_contract::{Id, TokenRole};
use ritornel_engine::{Clock, Entropy, PlaceCheck, SQLITE_VERSION, ServerStore};
#[cfg(feature = "transcode")]
use ritornel_transcode::{
    Encoder, EncoderId, FlacEncoder, LameEncoder, OpusEncoder, TranscodeCache, TranscodePool,
};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::credential::{self, Credential};
use crate::data_dir::HeldDir;
#[cfg(feature = "transcode")]
use crate::dispatch::Transcodes;
use crate::dispatch::{Core, CoreServices, LocalMediaKey, LookupRun, OpenedStores};
use crate::jobs::Worker;
use crate::listener::{self, Listening};
use crate::playback;
use crate::preparing::Steps;
use crate::server_json::ServerJson;
use crate::ticket::Tickets;
use crate::{Bounds, Error, Listen, Run, library, memory};

#[cfg(feature = "transcode")]
async fn probe_encoders() -> Vec<EncoderId> {
    let (lame, opus, flac) = tokio::join!(
        tokio::task::spawn_blocking(|| LameEncoder.probe()),
        tokio::task::spawn_blocking(|| OpusEncoder.probe()),
        tokio::task::spawn_blocking(|| FlacEncoder.probe())
    );
    [("lame", lame), ("opusenc", opus), ("flac", flac)]
        .into_iter()
        .filter_map(|(family, result)| {
            match result
                .map_err(std::io::Error::other)
                .and_then(|probe| probe)
            {
                Ok(id) => id,
                Err(error) => {
                    warn!(family, %error, "audio encoder probe failed");
                    None
                }
            }
        })
        .collect()
}

/// The name a new server gets. The owner renames it when there is a call to
/// do that with.
pub(crate) const DEFAULT_NAME: &str = "Ritornel server";

/// Runs [`Core::abandon`] when a server is dropped without [`Server::stop`].
/// After a clean stop the shutdown steps are idempotent no-ops.
#[derive(Debug)]
struct Transports(Arc<Core>);

impl Drop for Transports {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// A running server.
#[derive(Debug)]
pub struct Server {
    core: Arc<Core>,
    #[cfg(feature = "transcode")]
    transcodes: Arc<Transcodes>,
    /// The worker that runs jobs.
    worker: Worker,
    /// The satellite master puller and outbox listen delivery worker.
    playback: playback::Workers,
    /// The task that scrobbles.
    scrobbler: crate::lastfm::Scrobbler,
    /// The task that watches the hub's folders.
    watcher: crate::watch::Watcher,
    /// The threads that tend the players and folders synced from here.
    #[cfg(feature = "portable-sync")]
    synced: crate::devices::Tending,
    /// Server-owned background loops (`moves`, `hub`, `devices`, `awake`,
    /// `sweep`), cancelled via `core.begin_shutdown()` and joined on stop
    /// (and aborted on drop if never stopped).
    background: JoinSet<()>,
    transports: Transports,
    listening: Listening,
    bounds: Bounds,
    server_json: ServerJson,
    // Dropped last: the directory is let go once everything in it is
    // closed.
    _held: HeldDir,
}

impl Server {
    /// Starts a server on a data directory this process holds: opens and
    /// migrates `server.db`, makes sure the server has its identity and the
    /// credential file its token, opens `library.db` if this server is a
    /// library's hub, binds the listener, and only then writes
    /// `server.json`.
    ///
    /// It must be called on a Tokio runtime, and the listener runs on that
    /// runtime.
    pub async fn start(
        held: HeldDir,
        listen: Listen,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        Self::start_with(held, listen, clock, entropy, Bounds::default()).await
    }

    /// Starts a server as [`start`](Self::start) does, with bounds other
    /// than the usual ones. A test makes them small to reach them.
    pub async fn start_with(
        held: HeldDir,
        listen: Listen,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        bounds: Bounds,
    ) -> Result<Self, Error> {
        Self::start_run(held, listen, clock, entropy, bounds, Run::default()).await
    }

    /// Starts a server as [`start_with`](Self::start_with) does, and says
    /// how this run does its jobs: under which boot ID it claims them, and
    /// how a scan runs.
    pub async fn start_run(
        held: HeldDir,
        listen: Listen,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        bounds: Bounds,
        run: Run,
    ) -> Result<Self, Error> {
        let dir = held.dir();
        let tickets = Tickets::new(Arc::clone(&entropy), bounds.ticket_life);
        // What takes more than a moment before the server listens is said
        // in `preparing.json`, until `server.json` replaces it.
        let steps = Steps::with_delay(&dir.preparing_json(), bounds.preparing_delay);
        // Nothing is migrated without a copy of it.
        let started_ms = clock.now_ms();
        let before =
            crate::backup::before_migrating(dir, run.backup_dir.as_deref(), started_ms, &|step| {
                steps.begin(PreparingPhase::from(step));
            })?;
        let store = ServerStore::open(&dir.server_db(), clock.clone(), entropy.clone())?;
        info!(
            sqlite = SQLITE_VERSION,
            schema_version = store.schema_version(),
            migrations_applied = store.migrations_applied(),
            "server.db is open"
        );

        let first_name = run.name.as_deref().unwrap_or(DEFAULT_NAME);
        let (mut identity, issued) = store.ensure_identity(first_name)?;
        if issued.is_some() {
            info!(server_id = %identity.server_id, "first start: created this server's identity");
        }
        // A name given in the settings wins over the stored one at every
        // start, so a machine nobody sits at is called what its settings
        // say. Without one, a server is named after its computer while it
        // still has the default name, so that a hub's satellites and a
        // satellite's hub say which machine each is; a name someone chose
        // is kept.
        if let Some(name) = run.name.as_deref() {
            if name != identity.name
                && let Some(renamed) = store.rename(name)?
            {
                info!(name, "renamed by the name setting");
                identity = renamed;
            }
        } else if let Some(name) = run.computer_name.as_deref()
            && name != identity.name
            && identity.name == DEFAULT_NAME
            && let Some(renamed) = store.rename(name)?
        {
            info!(name = %renamed.name, "this server is named after its computer");
            identity = renamed;
        }
        let (credential, verifier) = credential::ensure(&store, &dir.credential(), issued)?;
        match credential {
            Credential::Replaced => warn!(
                "the credential file was missing or not the local credential: the old session is \
                 revoked and a new token is in the file"
            ),
            kept_or_issued => info!(credential = kept_or_issued.as_str(), "local credential"),
        }

        let (identity, library) = library::open(dir, &store, identity, &clock, &entropy)?;
        steps.end_phase();
        store.prune_receipts()?;
        crate::dispatch::record_backup(
            &store,
            started_ms,
            before.taken.as_ref(),
            before.failed.as_deref(),
        );
        crate::backup::migrations_finished(dir);
        // A hub renamed at start, as after its computer's name, keeps the
        // library's registry of servers in step, and one a crash or a
        // failed write left behind catches up.
        if let Some(library) = &library
            && let Err(error) = library::keep_registry_name(library, &identity)
        {
            warn!(%error, "the library's registry of servers could not be kept in step with this server's name");
        }

        // This run holds the directory's lock, so whatever run claimed a
        // job before it is gone: each such job goes back in the queue, and
        // carries on from what it had committed.
        let boot_id = match run.boot_id {
            Some(boot_id) => boot_id,
            None => ritornel_engine::new_id(clock.now_ms(), &*entropy)?,
        };
        #[cfg(not(feature = "portable-sync"))]
        store.fail_jobs_left(
            <ritornel_contract::methods::DevicesSync as ritornel_contract::methods::Method>::NAME,
            "this server was built without portable sync",
        )?;
        #[cfg(not(feature = "transcode"))]
        settle_disabled_transcode_jobs(&store)?;
        // Fail any disc jobs left by an earlier run and reconcile disc
        // workspaces + drive profiles BEFORE generic job requeueing.
        {
            #[cfg(feature = "discs")]
            let disc_reason = "the server stopped before the disc job had ended";
            #[cfg(not(feature = "discs"))]
            let disc_reason = "this server was built without CD ripping";
            for kind in [
                "discs.rip",
                "discs.keep",
                "discs.lookup",
                "discs.calibrate",
                "discs.verify",
            ] {
                store.fail_jobs_left(kind, disc_reason)?;
            }
        }
        #[cfg(feature = "discs")]
        {
            crate::discs::reconcile_on_startup(
                dir.root(),
                identity.library_id,
                &crate::logs::utc(clock.now_ms()),
            )
            .map_err(|source| Error::Io {
                doing: "reconcile",
                path: dir.root().join("discs"),
                source,
            })?;
            let profiles = crate::discs_store::DiscsStore::new(dir.root())
                .map_err(|source| Error::Io {
                    doing: "reconcile",
                    path: dir.root().join("discs"),
                    source,
                })?
                .profiles();
            crate::discs::flush_pending_profiles(&profiles, &store)?;
        }
        let requeued = store.requeue_jobs_of_other_runs(boot_id)?;
        if requeued > 0 {
            info!(requeued, "jobs that an earlier run left are queued again");
        }

        // Scrobbling goes on only where it was turned on: a copy of the data
        // directory, or one put back from a backup, would send as the same
        // session as the server it came from.
        match store.check_scrobbling_place("lastfm", dir.place().as_ref())? {
            PlaceCheck::Same => {}
            PlaceCheck::Moved { from } => warn!(
                turned_on_in = %from,
                "Last.fm scrobbling was turned on in another data directory or on another \
                 machine, which this one was copied or moved from: it is off here until you \
                 turn it on again with `ritornelctl lastfm scrobbling on`"
            ),
            PlaceCheck::Unknown => warn!(
                "this machine's identity, or where Last.fm scrobbling was turned on, cannot be \
                 read, so scrobbling, which is bound to both, is off"
            ),
            PlaceCheck::Restored => warn!(
                "this data directory was put back from a backup: Last.fm scrobbling is off \
                 until you turn it on again with `ritornelctl lastfm scrobbling on`"
            ),
        }

        let restored_held = if let Some(library) = &library {
            // The catalog first, since plays are derived against it. The
            // server does not start on either unfinished: what it would
            // serve is derived under another build's rules, while what it
            // derived from then on would be under this one's.
            catalog_catch_up(library, &steps).inspect_err(|failed| {
                error!(
                    error = %failed,
                    "the derived catalog projections could not catch up at startup: \
                     the server does not start on it"
                );
            })?;
            // A rebuild commits in batches and stays marked until its last
            // one, so one cut off is begun again at the next start.
            history_rule(library, &steps).inspect_err(|failed| {
                error!(
                    error = %failed,
                    "the listening history could not be derived again under this build's play \
                     rule: it is derived again at the next start, and the server does not \
                     start on it"
                );
            })?;
            // Nothing served today stands on it, and what is not read yet
            // is said, so the server starts without it.
            let gain = library.read_replay_gain_with_progress(
                || steps.begin(PreparingPhase::Gain),
                |done, total| steps.set_progress(done, total),
            );
            steps.end_phase();
            match gain {
                Ok(0) => {}
                Ok(files) => info!(files, "read the ReplayGain of files scanned before"),
                Err(failed) => warn!(
                    error = %failed,
                    "the ReplayGain of files scanned before could not be read"
                ),
            }
            // A scrobble a dead run was sending may have arrived: only an
            // import can say.
            let abandoned = library.history().abandon_sending()?;
            if abandoned > 0 {
                warn!(
                    abandoned,
                    "scrobbles an earlier run was sending are marked unknown"
                );
            }
            // A library put back from a backup: what Last.fm took after it
            // is not known until an import has run.
            let session = store.service_session("lastfm")?;
            // The backup's own `server.db` has scrobbling off. Where only
            // `library.db` was put back, it is turned off here, so that
            // plays from before the restore stay before the time it is next
            // turned on. This comes before the library is stamped as opened:
            // a start cut off between the two does it again.
            if session
                .as_ref()
                .is_some_and(|session| session.scrobble_from_ms.is_some())
                && library.history().newly_restored()?
            {
                store.set_scrobbling("lastfm", None)?;
                warn!(
                    "the library was put back from a backup: Last.fm scrobbling is off until \
                     you turn it on again with `ritornelctl lastfm scrobbling on`"
                );
            }
            let active_account = session.map(|session| session.account);
            if let Some(held) = library.history().opened_restored(active_account)? {
                info!(
                    backup_taken_at = %crate::logs::utc(held.taken_at_ms),
                    "the library was restored from a backup: nothing is scrobbled until an \
                     import from Last.fm has run"
                );
                true
            } else {
                false
            }
        } else {
            false
        };
        let audio_telemetry = Arc::new(playback::AudioTelemetry::default());
        let player = playback::restore(
            &store,
            library.as_ref(),
            &run.playback,
            identity.server_id,
            boot_id,
            &clock,
            &entropy,
            Arc::clone(&audio_telemetry),
        )?;
        // Drain local staged/outbox listens into a restored library before
        // background workers start so Last.fm restore reconciliation sees them.
        #[cfg(any(test, feature = "test-hooks"))]
        let restored_held = restored_held && !run.playback.fail_after_ingest;
        if restored_held && let Some(library) = &library {
            playback::deliver_startup_outbox(&store, library, &*clock, boot_id);
        }

        let listener = listener::bind(listen).await?;
        let endpoint = listener.local_addr().map_err(Error::Runtime)?;
        let store = Arc::new(store);
        #[cfg(feature = "transcode")]
        let transcodes = {
            let transcode_cache =
                TranscodeCache::open(&store, &dir.cache()?, run.transcode.budget)?;
            let transcode_pool =
                TranscodePool::new(store.inner_arc(), transcode_cache, run.transcode.workers)?;
            Arc::new(Transcodes {
                pool: Arc::new(transcode_pool),
                config: run.transcode,
                encoders: probe_encoders().await,
                origins: run.origins,
            })
        };
        // A build with the test hooks identifies albums only where a test
        // names a server. Its client sends nothing beyond loopback.
        #[cfg(any(test, feature = "test-hooks"))]
        let enabled = run.lookups.enabled && run.musicbrainz != crate::MusicBrainzServer::default();
        #[cfg(not(any(test, feature = "test-hooks")))]
        let enabled = run.lookups.enabled;
        let policy = Arc::new(run.identification.policy()?);
        let mb_set = crate::dispatch::musicbrainz_services(&run.musicbrainz, Arc::clone(&policy));
        let (catalogue, online, disc_source, mb_details) = match mb_set {
            Some(set) => (
                Some(set.catalogue),
                Some(set.online),
                {
                    #[cfg(feature = "discs")]
                    {
                        Some(set.disc_source)
                    }
                    #[cfg(not(feature = "discs"))]
                    {
                        None::<()>
                    }
                },
                {
                    #[cfg(feature = "discs")]
                    {
                        Some(set.release_details)
                    }
                    #[cfg(not(feature = "discs"))]
                    {
                        None::<()>
                    }
                },
            ),
            None => (None, None, None, None),
        };
        #[cfg(not(feature = "discs"))]
        let _ = (disc_source, mb_details);
        #[cfg(feature = "musicbrainz")]
        let credits = online.as_ref().filter(|_| enabled).map(|online| {
            let discogs = run.lookups.discogs.then(|| run.discogs.service());
            online.credits(discogs.flatten(), run.lookups)
        });
        #[cfg(not(feature = "musicbrainz"))]
        let credits = None;
        #[cfg(all(feature = "discs", feature = "discogs"))]
        let discogs_details = run
            .lookups
            .discogs
            .then(|| run.discogs.details_service())
            .flatten();
        #[cfg(all(feature = "discs", not(feature = "discogs")))]
        let discogs_details = None;
        let lookups_flags = crate::Lookups {
            enabled,
            ..run.lookups
        };
        let lookups = LookupRun::new(lookups_flags, &run.musicbrainz, &run.discogs, &run.origins);
        let stores = OpenedStores::new(store, library);
        let core = Core::new(
            stores,
            &identity,
            dir,
            verifier,
            clock,
            entropy,
            CoreServices {
                bounds,
                private_port: listen.is_private().then_some(endpoint.port()),
                audio_telemetry,
                host_audio: run.playback.host_audio.clone(),
                #[cfg(any(test, feature = "test-hooks"))]
                fail_after_ingest: run.playback.fail_after_ingest,
                #[cfg(any(test, feature = "test-hooks"))]
                audio_pace: run.audio_pace,
                lastfm: Some(crate::lastfm::Lastfm::new(run.lastfm, dir.root())),
                musicbrainz_off: !run.lookups.musicbrainz,
                catalogue: catalogue.filter(|_| run.lookups.musicbrainz),
                #[cfg(feature = "discs")]
                disc_source: disc_source.filter(|_| run.lookups.musicbrainz),
                #[cfg(feature = "discs")]
                mb_details: mb_details.filter(|_| run.lookups.musicbrainz),
                #[cfg(feature = "discs")]
                discogs_details,
                #[cfg(feature = "discs")]
                lookups_flags,
                #[cfg(feature = "discs")]
                boot_id: Some(boot_id),
                online: online.filter(|_| enabled && run.lookups.musicbrainz),
                credits,
                lookups,
                policy: Some(Arc::clone(&policy)),
                watch: Some(crate::watch::Watching::new(run.watch)),
                backups: Some(crate::backup::Backups::new(run.backup_dir)),
                #[cfg(feature = "transcode")]
                transcodes: Some(Arc::downgrade(&transcodes)),
                cache_bytes: run.cache_bytes,
                start_up: crate::dispatch::StartUp {
                    listen,
                    log_level: run.log_level.unwrap_or(tracing::Level::INFO),
                    origins: run.origins,
                    #[cfg(feature = "discs")]
                    ripping: run.ripping,
                },
                #[cfg(any(feature = "upnp", feature = "portable-sync"))]
                external_start: Some((endpoint, boot_id)),
                external_players: run.external_players,
                keep_awake: run.keep_awake,
                #[cfg(feature = "portable-sync")]
                devices: run.devices,
                #[cfg(feature = "discs")]
                discs: run.discs,
            },
        )?;
        core.tidy_audio_cache(player.as_ref());
        if let Some(player) = player {
            core.set_player(player);
        }
        // Before a move left unfinished is taken up again: it may be theirs.
        core.start_external_players()?;
        let mut background = JoinSet::new();
        background.spawn(Arc::clone(&core).run_moves());
        let listening = Listening::start(Arc::clone(&core), tickets, listener, listen, bounds)?;
        info!(endpoint = %listening.endpoint(), "listening");
        core.start_discovery();
        if listen.is_private() {
            warn!(
                "listening on the private network: credentials require loopback or TLS; plain \
                 HTTP off loopback serves only the public descriptor, session-scoped cover media \
                 tokens, and renderer streams"
            );
        }
        // Before any job is claimed: a run of a device that an earlier run of
        // the server left open is closed first.
        #[cfg(feature = "portable-sync")]
        let synced = crate::devices::Tending::start(Arc::clone(&core)).map_err(Error::Runtime)?;
        let worker = Worker::start(Arc::clone(&core), boot_id, run.scan).map_err(Error::Runtime)?;
        let playback =
            playback::Workers::start(Arc::clone(&core), boot_id).map_err(Error::Runtime)?;
        let scrobbler = crate::lastfm::Scrobbler::start(Arc::clone(&core));
        let watcher = crate::watch::Watcher::start(Arc::clone(&core));
        background.spawn(crate::uplink::follow(Arc::clone(&core)));
        #[cfg(feature = "upnp")]
        background.spawn(crate::dispatch::follow_devices(Arc::clone(&core)));
        background.spawn(crate::awake::check(Arc::clone(&core)));
        background.spawn(crate::imports::sweep(Arc::clone(&core)));
        background.spawn(Arc::clone(&core).run_color_fill());
        background.spawn(crate::search_warm::run(Arc::clone(&core)));
        background.spawn(crate::identifying::run(Arc::clone(&core), policy));
        background.spawn(crate::crediting::run(Arc::clone(&core)));
        background.spawn(crate::lookup_hints::run(Arc::clone(&core)));

        // The server answers, so a client may be told where it is.
        let server_json = ServerJson::publish(
            &dir.server_json(),
            listening.local_endpoint(),
            identity.server_id,
        )?;
        drop(steps);
        Ok(Self {
            #[cfg(feature = "transcode")]
            transcodes,
            transports: Transports(Arc::clone(&core)),
            worker,
            playback,
            scrobbler,
            watcher,
            #[cfg(feature = "portable-sync")]
            synced,
            background,
            core,
            listening,
            bounds,
            server_json,
            _held: held,
        })
    }

    /// Machine-local audio and package cache for this run.
    #[cfg(feature = "transcode")]
    pub fn transcode_cache(&self) -> &TranscodeCache {
        self.transcodes.pool.cache()
    }

    /// Batch encoder and packager shared by callers on this server.
    #[cfg(feature = "transcode")]
    pub fn transcode_pool(&self) -> &TranscodePool {
        &self.transcodes.pool
    }

    /// Encoder programs discovered on this machine at startup.
    #[cfg(feature = "transcode")]
    pub fn encoders(&self) -> &[EncoderId] {
        &self.transcodes.encoders
    }

    /// The server's ID.
    pub fn server_id(&self) -> Id {
        self.core.server_id()
    }

    /// The server's public key, as 64 hex digits: what a client or a peer
    /// pins.
    pub fn public_key(&self) -> String {
        self.core.public_key()
    }

    /// The server's display name.
    pub fn name(&self) -> String {
        self.core.name()
    }

    /// Where the server listens: 127.0.0.1 and the port really bound.
    pub fn endpoint(&self) -> SocketAddr {
        self.listening.endpoint()
    }

    /// Opens a session on the in-memory transport with a named role's
    /// permissions and returns its two ends: where a client sends frames,
    /// as text, and where it receives them. Pass both ends to
    /// [`ritornel_client::Client::over_memory`] for typed RPCs and events.
    /// Call this from within a Tokio runtime so it can spawn the session.
    pub fn connect_in_memory(&self, role: TokenRole) -> (Sender<String>, Receiver<String>) {
        memory::attach(
            &self.core,
            self.core
                .as_owner(crate::session::SessionGrant::for_role(role)),
        )
    }

    /// Fetches a cover as JPEG bytes for the trusted app hosting this server.
    /// Uses the same sizes, cache and renderer as the artwork route.
    /// Poll this future on a Tokio runtime.
    pub async fn cover(&self, art: Id, size: u32) -> Result<Vec<u8>, crate::NoCover> {
        self.core.cover(art, size).await
    }

    /// Opens a session on the in-memory transport with an arbitrary set of
    /// permissions, for tests that exercise custom grants.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn connect_in_memory_with(
        &self,
        permissions: PermissionSet,
    ) -> (Sender<String>, Receiver<String>) {
        memory::attach(
            &self.core,
            self.core.as_owner(crate::session::SessionGrant::custom(
                permissions.matching_role(),
                permissions,
            )),
        )
    }

    /// As [`connect_in_memory_with`](Self::connect_in_memory_with), for the
    /// session `client` names rather than the local owner's, for tests of
    /// what a write is attributed to.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn connect_in_memory_as(
        &self,
        client: ritornel_engine::Client,
        permissions: PermissionSet,
    ) -> (Sender<String>, Receiver<String>) {
        memory::attach(
            &self.core,
            crate::session::Caller {
                client: Some(client),
                grant: crate::session::SessionGrant::custom(
                    permissions.matching_role(),
                    permissions,
                ),
            },
        )
    }

    /// Renames the server, keeps its row in the library's registry of
    /// servers in step on a hub, and sends its new status to every session
    /// subscribed to the `servers` topic. If the registry cannot be written,
    /// the new name is still stored and sent, and the error is returned;
    /// the registry is caught up at the next start or rename.
    ///
    /// No call of the contract does this yet; it is exposed so tests can
    /// change a server's status and exercise the `servers` topic.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn rename(&self, name: &str) -> Result<(), Error> {
        self.core.rename(name)
    }

    /// What the server shares, for a test to reach inside.
    #[cfg(test)]
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// Starts the system's media session, on a system that has one: for
    /// this server's player, and for one it follows, which a server with no
    /// player of its own may do as well. Only `serve` does, on the main thread that then
    /// runs the loop the session needs on macOS; a server in a test has
    /// none. MPRIS on Linux is served from `runtime`.
    #[cfg(feature = "media-session")]
    pub(crate) fn start_media_session(
        &self,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(), Error> {
        if crate::platform::HAS_MEDIA_SESSION {
            let session = crate::media_session::MediaSession::start(
                Arc::downgrade(&self.core),
                runtime.clone(),
            )
            .map_err(Error::Runtime)?;
            self.core.attach_media_session(session);
        }
        Ok(())
    }

    /// Developer-only: writes to the invented library `per_second` times a
    /// second until the server stops, as a scan running would. See
    /// `ritornel_engine::invent::Churn`.
    #[cfg(feature = "invent")]
    pub fn invent_churn(&self, per_second: u32) -> Result<(), Error> {
        self.core.invent_churn(per_second)
    }

    /// Developer-only, and for tests: one write to the invented library, of
    /// this kind, now.
    #[cfg(feature = "invent")]
    pub fn invent_step(
        &self,
        kind: ritornel_engine::invent::ChurnKind,
    ) -> Result<ritornel_engine::invent::Churned, Error> {
        self.core.invent_step(kind)
    }

    /// Applies a host-side audio hold (interruption or headphone disconnect).
    /// Sets the lock-free audio gate immediately so silence begins within one
    /// buffer without consuming ring frames, then pauses the local player.
    pub fn audio_hold(&self, resumable: bool) {
        self.core.host_audio_hold(resumable);
    }

    /// Releases a host-side audio hold under the local player lock, resuming
    /// playback only if `may_resume` is true and no controller command or
    /// non-resumable hold intervened.
    pub fn audio_release(&self, may_resume: bool) {
        self.core.host_audio_release(may_resume);
    }

    /// Handles an OS media-services reset: marks the current audio output
    /// lost, closes any open listen as `OutputLost`, tears down the dead
    /// output, and leaves the local player paused until the next Play.
    pub fn audio_reset(&self) {
        self.core.host_audio_reset();
    }

    /// Executes a system media-control command directly against this server's
    /// own player in-process, bypassing loopback sockets.
    pub fn local_media_key(&self, key: LocalMediaKey) -> Result<(), String> {
        self.core.local_media_key(key).map_err(|err| err.message)
    }

    /// Stops the server cleanly: it stops taking calls and closes its
    /// sockets, pauses the player, lets each job finish its step, then
    /// closes its databases, which empties their logs, then removes
    /// `server.json`.
    ///
    /// When this returns nothing of the server is running. A connection,
    /// transport, or background loop that has not ended by itself within its
    /// phase's stop grace is ended, and waited for until it is gone; a player
    /// actor that outlives its grace is aborted. Already-started calls and
    /// poisoned-slot disposals are waited for without a bound so a writer
    /// holding a store handle never outlives `close_store` and `HeldDir`.
    pub async fn stop(mut self) -> Result<(), Error> {
        // Phase 1 — Ingress: stop accepting new connections and close client
        // sessions before tearing down external renderers, keeping active
        // renderer HTTP streams alive until devices are told to stop, then
        // revoke stream grants, join the listener, and drain transports and
        // followers before dropping the abandon guard.
        self.listening.close();
        #[cfg(feature = "portable-sync")]
        self.synced.signal();
        self.core.stop_hub_within(self.bounds.stop_grace);
        let stop_by = tokio::time::Instant::now() + self.bounds.stop_grace;
        self.core.begin_shutdown();
        self.core.close_client_sessions();
        let core = Arc::clone(&self.core);
        let (external_actors, external_devices) =
            run_blocking(move || core.stop_external_players()).await?;
        for mut task in external_actors {
            if tokio::time::timeout_at(stop_by, &mut task).await.is_err() {
                warn!("an external player actor did not exit in time and was aborted");
                task.abort();
            }
        }
        self.core.wait_disposals().await;
        self.core.close_sessions();
        self.listening.stop().await;
        // Bound phase-1 ingress drain (transports and media followers) to one
        // `stop_grace` window; phase 2 gets its own fresh budget below.
        let drain_by = tokio::time::Instant::now() + self.bounds.stop_grace;
        let remaining = || drain_by.saturating_duration_since(tokio::time::Instant::now());
        self.core.end_transports(remaining()).await;
        #[cfg(feature = "media-session")]
        self.core.stop_media_target(remaining()).await;

        // Phase 2 — Control & background work: give background loops and local
        // player actor teardown their own fresh `stop_grace` window independent
        // of phase 1, stop media controls before pausing playback so no OS key
        // press can restart audio during teardown, wait for any active
        // poisoned-slot disposals (which may hold a cloned `ServerStore` inside
        // `drain_slot`), finish external stops, then stop the watcher, job
        // worker, portable sync, scrobbler, and any detached in-flight calls.
        let phase2_by = tokio::time::Instant::now() + self.bounds.stop_grace;
        let phase2_remaining = || phase2_by.saturating_duration_since(tokio::time::Instant::now());
        if !crate::transport::end_within(&mut self.background, phase2_remaining()).await {
            warn!("a background server task did not end in time and was aborted");
        }
        // Cancel any in-flight local audio open before joining the media-key
        // worker so a Play key press stalled opening audio unwinds promptly
        // for shutdown instead of waiting for `OPEN_TIMEOUT` (`output_lost`).
        let _local_cancel = self.core.begin_local_cancel();
        // Stop media controls before local playback pauses so no OS key press
        // can dispatch a command after teardown starts. A media session served
        // from the runtime (MPRIS) leaves the session bus while the runtime
        // still runs, and Windows' controls are let go while the hidden window
        // they are tied to is open. On macOS the session's thread is left to
        // end by itself (souvlaki may need the main run loop), while the
        // media-key worker is still stopped and joined here.
        #[cfg(feature = "media-session")]
        {
            let core = Arc::clone(&self.core);
            run_blocking(move || {
                if crate::platform::STOP_MEDIA_SESSION_WITH_SERVER {
                    core.stop_media_session();
                } else {
                    core.stop_media_keys();
                }
            })
            .await?;
        }
        // The player pauses, saves where it is, and closes its listen as a
        // shutdown. It goes before the jobs so a quit silences the music at once.
        let (run_id, local_actor) = run_blocking(move || self.playback.stop()).await?;
        drop(_local_cancel);
        if let Some(mut task) = local_actor
            && tokio::time::timeout_at(phase2_by, &mut task).await.is_err()
        {
            warn!("the local player actor did not exit in time and was aborted");
            task.abort();
        }
        self.core.wait_disposals().await;
        drop(self.transports);
        // What tells each device to stop has had the same grace from phase 1.
        for mut task in external_devices {
            if tokio::time::timeout_at(stop_by, &mut task).await.is_err() {
                warn!("a device did not answer its stop in time");
                task.abort();
            }
        }
        let core = Arc::clone(&self.core);
        run_blocking(move || playback::deliver_final(&core, run_id)).await?;
        // Before the watcher and the worker, which a rip being written ends with.
        #[cfg(feature = "discs")]
        {
            let core = Arc::clone(&self.core);
            let wait = phase2_remaining();
            run_blocking(move || core.discs().close(wait)).await?;
        }
        // The watcher first, so that it queues no scan the worker would
        // leave behind.
        self.watcher.stop().await;
        // The worker ends after the file it is reading or the write it is
        // making; any job it leaves is taken up again by the next run.
        run_blocking(move || self.worker.stop()).await?;
        // A read or sync of a device ends after the block it is writing,
        // and no job begins another.
        #[cfg(feature = "portable-sync")]
        run_blocking(move || self.synced.stop()).await?;
        // The scrobbler ends after the batch it is sending, before the stores
        // close (see `lastfm::Turn`).
        self.scrobbler.stop().await;
        self.core.wait_in_flight().await;

        // Phase 3 — Media & storage: every task holding a transcode lease or
        // store reference has been joined, so closing the pool releases its
        // `ServerStore` handle before both WALs are checkpointed and closed on
        // a blocking thread (emptying their logs).
        let core = Arc::clone(&self.core);
        run_blocking(move || {
            #[cfg(feature = "transcode")]
            let released = {
                let err = |msg| Error::Runtime(std::io::Error::other(msg));
                Arc::into_inner(self.transcodes)
                    .ok_or_else(|| err("transcode service is still in use"))
                    .and_then(|s| {
                        Arc::into_inner(s.pool)
                            .ok_or_else(|| err("a transcode download is still in use"))
                    })
                    .and_then(|pool| pool.close().map_err(Error::Store))
            };
            #[cfg(not(feature = "transcode"))]
            let released: Result<(), Error> = Ok(());
            released.and(core.close_store())
        })
        .await??;
        self.server_json.remove()
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|failed| Error::Runtime(std::io::Error::other(failed)))
}

/// Derives history again if any play was judged by a rule other than the
/// one this program has: the rule changes by rebuilding ("Incremental
/// updates and rebuilds" in docs/internals/history.md).
fn history_rule(library: &ritornel_engine::LibraryStore, steps: &Steps) -> Result<(), Error> {
    if !library
        .history()
        .history_needs_rebuild()
        .map_err(Error::Library)?
    {
        return Ok(());
    }
    let _phase = steps.enter(PreparingPhase::History);
    let request = ritornel_engine::WriteRequest {
        method: "history.rebuild",
        command: None,
        client: None,
    };
    library
        .history()
        .rebuild_history_with_progress(
            request,
            false,
            |done, total| steps.set_progress(done, total),
            |rebuilt| format!("{} plays, {} changed", rebuilt.after, rebuilt.changed),
        )
        .map_err(Error::Library)
        .map(|done| info!(%done, "history is derived again under the play rule in force"))
}

/// Catches up any unprojected catalog writes (`projected_catalog_revision <
/// catalog_revision`) before the server starts serving reads, without the
/// interactive 30-second RPC deadline.
fn catalog_catch_up(library: &ritornel_engine::LibraryStore, steps: &Steps) -> Result<(), Error> {
    let _phase = steps.end_on_drop();
    let wait = library
        .catch_up_catalog_unbounded_with(
            || steps.begin(PreparingPhase::Catalog),
            Some(steps.progress_sink()),
        )
        .map_err(Error::Library)?;
    if !wait.projected {
        return Err(Error::Library(ritornel_engine::Error::Io(
            std::io::Error::other("catalog catch-up did not finish at startup"),
        )));
    }
    if wait.resolved != ritornel_engine::Resolved::default() {
        info!(
            projected_catalog_revision = wait.projected_catalog_revision,
            "the derived catalog caught up at startup"
        );
    }
    Ok(())
}

#[cfg(not(feature = "transcode"))]
fn settle_disabled_transcode_jobs(store: &ServerStore) -> Result<(), ritornel_engine::Error> {
    for kind in [crate::dispatch::ENCODE_JOB, crate::dispatch::PRUNE_JOB] {
        store.fail_jobs_left(kind, crate::dispatch::DISABLED_TRANSCODE_REASON)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{CommandId, PlayerId};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use ritornel_contract::{Frame, Notification, route};
    use ritornel_engine::{OsEntropy, SystemClock};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpSocket, TcpStream};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    use super::*;
    use crate::session::Session;
    use crate::testing::Scratch;

    /// How long a test may take before it is failed.
    const WAIT: Duration = Duration::from_secs(60);

    /// Runs a test on a thread and a one-threaded runtime of its own, and
    /// fails it if it has not finished in [`WAIT`]. The tests here are
    /// about the runtime not being held up, and a runtime that is held up
    /// cannot fail its own test.
    fn watched<Test: Future<Output = ()>>(test: impl FnOnce() -> Test + Send + 'static) {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test());
            let _ = done.send(());
        });
        match finished.recv_timeout(WAIT) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => {
                panic!("the runtime was held up: the test did not finish within {WAIT:?}")
            }
            Err(RecvTimeoutError::Disconnected) => panic!("the test failed on its own thread"),
        }
    }

    async fn start(scratch: &Scratch) -> Server {
        start_with(scratch, Bounds::default()).await
    }

    /// A library whose catalog is not yet projected, as when its derived
    /// rows are gone, is projected up to its catalog revision before the
    /// server serves it.
    #[test]
    fn catalog_catch_up_projects_unprojected_library() {
        let scratch = Scratch::new();
        let path = scratch.path().join("library.db");
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let request = ritornel_engine::WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = ritornel_engine::LibraryStore::create(
            &path,
            &identity,
            request,
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 1,
            seed: 1,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (100, 140),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 DELETE FROM search_text;
                 DELETE FROM artist_tile_shelf;
                 DELETE FROM track;
                 DELETE FROM release;
                 DELETE FROM release_group;
                 UPDATE library_meta SET projected_catalog_revision = 0;",
            )
            .unwrap();
        let state = || -> (i64, i64, i64) {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT catalog_revision, projected_catalog_revision,
                        (SELECT count(*) FROM track) FROM library_meta",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        let (catalog, projected, tracks) = state();
        assert!(
            catalog > 0 && projected == 0 && tracks == 0,
            "{catalog}, {projected}, {tracks}"
        );
        let library =
            ritornel_engine::LibraryStore::open(&path, identity.server_id, clock, entropy).unwrap();
        let steps = Steps::with_delay(
            &scratch.path().join("preparing.json"),
            Duration::from_secs(60),
        );
        catalog_catch_up(&library, &steps).unwrap();
        library.close().unwrap();
        let (caught_up, projected, tracks) = state();
        assert_eq!((caught_up, projected), (catalog, catalog));
        assert!(tracks > 0);
    }

    /// A library left with its catalog unprojected, as by a crash mid-scan,
    /// and a history rebuild cut off starts with the catalog projected
    /// first, so the plays are derived against it and come out as they were.
    #[tokio::test(flavor = "multi_thread")]
    async fn startup_projects_catalog_before_rebuilding_history() {
        let scratch = Scratch::new();
        let (data, root) = (scratch.path().join("data"), scratch.path().join("music"));
        let args = ["invent", "--data-dir", data.to_str().unwrap()]
            .into_iter()
            .chain(["--root", root.to_str().unwrap(), "--albums", "3"])
            .chain(["--cover-min", "100", "--cover-max", "140"])
            .chain(["--plays", "60", "--years", "1", "--zone", "UTC"]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::run(args.map(Into::into), &|_| None, &mut out, &mut err);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let path = data.join("library.db");
        let state = || -> (String, String, String, bool) {
            rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT
                       (SELECT group_concat(hex(public_uuid) || ':' || id) FROM
                         (SELECT * FROM track ORDER BY public_uuid)),
                       (SELECT group_concat(hex(public_uuid) || ':' || ifnull(track_id, '')
                         || ':' || ifnull(recording_id, '') || ':' || counts) FROM
                         (SELECT * FROM play_event ORDER BY public_uuid)),
                       (SELECT group_concat(tile_key || ':' || plays) FROM
                         (SELECT * FROM album_play_totals ORDER BY listener_id, tile_key)),
                       projected_catalog_revision = catalog_revision
                         AND history_rebuild_pending = 0
                     FROM library_meta",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        };
        let normal = state();
        assert!(normal.3 && normal.1.contains(':'), "{normal:?}");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 DELETE FROM search_text;
                 DELETE FROM artist_tile_shelf;
                 DELETE FROM track;
                 DELETE FROM release;
                 DELETE FROM release_group;
                 UPDATE library_meta SET projected_catalog_revision = 0;",
            )
            .unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers = ServerStore::open(&data.join("server.db"), clock.clone(), entropy.clone());
        let servers = servers.unwrap();
        let hub = servers.ensure_identity("desk").unwrap().0.server_id;
        servers.close().unwrap();
        let library = ritornel_engine::LibraryStore::open(&path, hub, clock, entropy).unwrap();
        let request = ritornel_engine::WriteRequest {
            method: "history.rebuild",
            command: None,
            client: None,
        };
        library.start_history_rebuild(request, None).unwrap();
        library.close().unwrap();
        let held = HeldDir::take(data.clone()).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let listen = Listen::on_port(0);
        let server = Server::start_run(
            held,
            listen,
            clock,
            entropy,
            Bounds::default(),
            Run::default(),
        );
        server.await.unwrap().stop().await.unwrap();
        assert_eq!(state(), normal);
    }

    #[test]
    fn whether_the_player_plays_is_read_without_waiting_on_the_player() {
        watched(|| async {
            let scratch = Scratch::new();
            let run = Run {
                playback: crate::PlaybackRun {
                    output: Some(crate::Output::Null { speed: 1 }),
                    ..crate::PlaybackRun::default()
                },
                ..Run::default()
            };
            let server = Server::start_run(
                HeldDir::take(scratch.path().join("data")).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                run,
            )
            .await
            .unwrap();
            // A call holds the player, as one that waits on the hub does,
            // on a thread of its own.
            let core = Arc::clone(server.core());
            let (held, holding) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let holder = {
                let core = Arc::clone(&core);
                std::thread::spawn(move || {
                    let _player = core.hold_player();
                    held.send(()).unwrap();
                    let _ = released.recv();
                })
            };
            holding.recv().unwrap();
            // What the hub's ping reads, on the runtime, answers meanwhile:
            // waiting there would hold up the runtime the call waits on.
            assert!(!core.playing());
            release.send(()).unwrap();
            holder.join().unwrap();
            server.stop().await.unwrap();
        });
    }

    /// Observes the hub's internal track-start reports, which are not client topics.
    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_one_reports_each_start_on_the_satellites_presence_connection() {
        use ritornel_client::Client;
        use ritornel_contract::methods::{LibraryCreate, LibraryScan, SourcesAdd};
        use ritornel_contract::{
            Event, LibraryCreateParams, LinkPlayerEvent, ScanStartParams, SourcesAddParams, Topic,
        };
        let exercise = async {
            let scratch = Scratch::new();
            let hub = start(&scratch).await;
            let desk = Server::start_run(
                HeldDir::take(scratch.path().join("desk")).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run {
                    playback: crate::PlaybackRun {
                        output: Some(crate::Output::Null { speed: 5 }),
                        ..Default::default()
                    },
                    ..Run::default()
                },
            )
            .await
            .unwrap();
            let controller = async |s: &Server| {
                let (out, incoming) = s.connect_in_memory(TokenRole::Owner);
                let c = Client::over_memory(out, incoming);
                c.call_raw(
                    "server.hello",
                    json!({
                        "name": "listener",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
                c
            };
            let key = || ritornel_client::idempotency_key().unwrap();
            let mut h = controller(&hub).await;
            let d = controller(&desk).await;
            h.call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
            let music = scratch.path().join("album");
            std::fs::create_dir(&music).unwrap();
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/audio/a.flac"),
                music.join("one.flac"),
            )
            .unwrap();
            let source = h
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: key().into(),
                    name: "album".to_owned(),
                    path: music.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap()
                .source;
            h.subscribe(&[Topic::Jobs, Topic::Players]).await.unwrap();
            let scan = h
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: source.source_id,
                })
                .await
                .unwrap()
                .job;
            loop {
                if let Some(Ok(Event::Jobs(e))) = h.next_event().await
                    && e.job.job_id == scan.job_id
                    && e.job.state.ended()
                {
                    break;
                }
            }
            let list = h
                .call_raw("sources.items", json!({"path":music}))
                .await
                .unwrap();
            let appearance = list["tracks"][0]["trackId"].clone();
            let invite = h
                .call_raw(
                    "link.invite",
                    json!({"routes":[hub.endpoint().to_string()], "role": "personal"}),
                )
                .await
                .unwrap();
            d.call_raw(
                "link.manage",
                json!({"type":"join","commandId":CommandId::from(key()),"link":invite["link"]}),
            )
            .await
            .unwrap();
            loop {
                if matches!(h.next_event().await, Some(Ok(Event::Players))) {
                    break;
                }
            }
            let topics = [Topic::Playback, Topic::Progress, Topic::Queue];
            h.call_raw(
                "events.subscribe",
                json!({"playerId":PlayerId::from(desk.server_id()), "topics":topics}),
            )
            .await
            .unwrap();
            let forged = json!({
                "topic":"queue",
                "playerId":PlayerId::from(desk.server_id()),
                "queueRevision":1,
            });
            assert!(
                matches!(h.call_raw("link.event", forged).await, Err(ritornel_client::Error::Call(e)) if e.kind() == ritornel_contract::ErrorCode::Forbidden)
            );
            let mut events = hub.core.player_events();
            d.call_raw(
                "playback.set",
                json!({"commandId":CommandId::from(key()),"repeat":"one"}),
            )
            .await
            .unwrap();
            d.call_raw(
                "playback.play",
                json!({
                    "commandId":CommandId::from(key()),
                    "source":{"type":"tracks","trackIds": [appearance]},
                }),
            )
            .await
            .unwrap();
            for _ in 0..2 {
                loop {
                    let (player, event) = events.recv().await.unwrap();
                    if let LinkPlayerEvent::Began {
                        track_id: appearance_id,
                        duration_ms,
                    } = event
                    {
                        assert_eq!(player, desk.server_id());
                        assert_eq!(json!(appearance_id), appearance);
                        assert!(duration_ms > 0);
                        break;
                    }
                }
            }
            let mut received = std::collections::BTreeSet::new();
            while received.len() < topics.len() {
                let event = h.next_event().await.unwrap().unwrap();
                if event.topic().is_per_player() {
                    assert_eq!(event.player(), Some(desk.server_id()));
                    received.insert(event.topic());
                }
            }
            // This client holds a subscription on its own connection to the hub.
            // Dropping it releases that session even while the desk stays online.
            d.call_raw(
                "events.subscribe",
                json!({"playerId":PlayerId::from(hub.server_id()), "topics":["queue"]}),
            )
            .await
            .unwrap();
            let upstream = hub
                .core
                .sessions()
                .into_iter()
                .find(|s| {
                    s.peer() == Some(desk.server_id())
                        && s.subscriptions()
                            .get(&None)
                            .is_some_and(|t| t.contains(&Topic::Queue))
                })
                .unwrap();
            drop(d);
            upstream.closed().await;
            assert!(upstream.subscriptions().is_empty());
            desk.stop().await.unwrap();
            hub.stop().await.unwrap();
        };
        tokio::time::timeout(WAIT, exercise).await.unwrap();
    }

    #[tokio::test]
    async fn scrobbling_goes_on_only_on_the_machine_it_was_turned_on_on() {
        // As a raw copy at the same path on another machine starts, and on
        // one whose identity cannot be read.
        let elsewhere: [fn() -> Option<String>; 2] =
            [|| Some("another machine".to_owned()), || None];
        for elsewhere in elsewhere {
            let here: fn() -> Option<String> = || Some("this machine".to_owned());
            let scratch = Scratch::new();
            let root = scratch.path().join("data");
            let start_on = async |machine_id| {
                let server = Server::start(
                    HeldDir::take(root.clone()).unwrap().on_machine(machine_id),
                    Listen::on_port(0),
                    Arc::new(SystemClock),
                    Arc::new(OsEntropy),
                )
                .await
                .unwrap();
                server.stop().await.unwrap();
            };
            let store = || {
                ServerStore::open(
                    &root.join("server.db"),
                    Arc::new(SystemClock),
                    Arc::new(OsEntropy),
                )
                .unwrap()
            };
            let since = || {
                let session = store().service_session("lastfm").unwrap().unwrap();
                session.scrobble_from_ms
            };
            start_on(here).await;
            let place = crate::data_dir::DataDir::prepare(root.clone())
                .unwrap()
                .on_machine(here)
                .place()
                .unwrap();
            let account = ritornel_contract::Id::from_bytes([7; 16]);
            let key = ritornel_engine::ServiceKey::new("KEY");
            store()
                .save_service_session("lastfm", account, "someone", &key, false)
                .unwrap();
            store().set_scrobbling("lastfm", Some(&place)).unwrap();
            start_on(here).await;
            assert!(since().is_some(), "where it was turned on, it goes on");

            start_on(elsewhere).await;
            assert_eq!(since(), None);
            // And stays off, where it was turned on as well, until it is
            // turned on again.
            for machine in [elsewhere, here] {
                start_on(machine).await;
                assert_eq!(since(), None);
            }
            store().set_scrobbling("lastfm", Some(&place)).unwrap();
            start_on(here).await;
            assert!(since().is_some());
        }
    }

    async fn start_with(scratch: &Scratch, bounds: Bounds) -> Server {
        Server::start_with(
            HeldDir::take(scratch.path().join("data")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            bounds,
        )
        .await
        .unwrap()
    }

    /// How many tasks are alive on this test's runtime. Before a server
    /// starts it is the test's own, and after a stop it must be that again.
    fn alive() -> usize {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    }

    /// A frame of about this many bytes, for the server to send.
    fn frame(bytes: usize) -> Frame {
        Frame::Notification(Notification {
            method: "test".to_owned(),
            params: Some(Value::String("x".repeat(bytes))),
        })
    }

    /// Waits until the session's transport has taken every queued frame in
    /// hand to send it.
    async fn taken(session: &Session) {
        while session.unsent() > 0 {
            tokio::task::yield_now().await;
        }
    }

    /// The one session a server has, once its transport has opened it.
    async fn only_session(server: &Server) -> Arc<Session> {
        loop {
            if let [session] = &server.core.sessions()[..] {
                return Arc::clone(session);
            }
            tokio::task::yield_now().await;
        }
    }

    fn credential(scratch: &Scratch) -> ritornel_client::Credential {
        ritornel_client::Credential::new(
            std::fs::read_to_string(scratch.path().join("data/credential")).unwrap(),
        )
    }

    fn request(id: u32, method: &str, params: &Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    }

    fn hello(id: u32) -> String {
        let params = json!({
            "name": "test",
            "kind": "cli",
            "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        request(id, "server.hello", &params)
    }

    #[test]
    #[allow(clippy::await_holding_lock)]
    fn a_call_waiting_on_the_database_holds_up_nothing_else() {
        watched(|| async {
            let scratch = Scratch::new();
            let server = start(&scratch).await;
            let (to_server, mut from_server) = server.connect_in_memory(TokenRole::Owner);

            // The database is busy, as under a long write, and a call
            // arrives that has to wait for it.
            let busy = server.core.stall();
            to_server.send(hello(1)).await.unwrap();

            // The runtime's one thread is not what waits. A credential is
            // still checked and a route still answered, more than once.
            for _ in 0..3 {
                ritornel_client::health(server.endpoint(), &credential(&scratch))
                    .await
                    .unwrap();
            }
            ritornel_client::descriptor(server.endpoint())
                .await
                .unwrap();
            assert!(from_server.try_recv().is_err());

            drop(busy);
            let answer: Value = serde_json::from_str(&from_server.recv().await.unwrap()).unwrap();
            assert_eq!(answer["id"], 1);
            assert_eq!(answer["result"]["tokenRole"], "owner");
            server.stop().await.unwrap();
        });
    }

    /// A grace no passing test comes near. A stop that takes this long has
    /// ended a transport by force, where closing its session should have.
    const LONG_GRACE: Duration = Duration::from_secs(30);

    #[test]
    fn a_stop_ends_a_transport_in_memory_whose_client_has_stopped_reading() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            let bounds = Bounds {
                stop_grace: LONG_GRACE,
                ..Bounds::default()
            };
            let server = start_with(&scratch, bounds).await;
            let (_to_server, from_server) = server.connect_in_memory(TokenRole::Owner);
            let session = only_session(&server).await;

            // The client reads nothing. The channel holds as many frames as
            // it holds, and the transport has taken one more in hand: it is
            // waiting to send it, and nothing will let it.
            for _ in 0..=memory::WAITING {
                session.reply(frame(8));
            }
            taken(&session).await;
            assert_eq!(from_server.len(), memory::WAITING);

            let stopping = Instant::now();
            server.stop().await.unwrap();
            assert!(stopping.elapsed() < LONG_GRACE, "{:?}", stopping.elapsed());
            // The transport is gone, and so is everything else of the
            // server's.
            assert!(from_server.is_closed());
            assert_eq!(alive(), before);
        });
    }

    #[test]
    fn a_stop_ends_a_transport_over_a_socket_whose_client_has_stopped_reading() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            let bounds = Bounds {
                stop_grace: LONG_GRACE,
                ..Bounds::default()
            };
            let server = start_with(&scratch, bounds).await;

            // A client that takes in as little as the system lets it, and
            // after the upgrade reads nothing at all.
            let socket = TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let stream = socket.connect(server.endpoint()).await.unwrap();
            let token = std::fs::read_to_string(scratch.path().join("data/credential")).unwrap();
            let mut request = format!("ws://{}{}", server.endpoint(), route::WS)
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                "authorization",
                format!("Bearer {}", token.trim()).parse().unwrap(),
            );
            let (client, _) = tokio_tungstenite::client_async(request, stream)
                .await
                .unwrap();
            let session = only_session(&server).await;

            // One frame, larger than everything the system will hold for a
            // connection in both directions. Once the transport has taken
            // it in hand, it is waiting on a write that cannot finish.
            session.reply(frame(32 << 20));
            taken(&session).await;

            let stopping = Instant::now();
            server.stop().await.unwrap();
            assert!(stopping.elapsed() < LONG_GRACE, "{:?}", stopping.elapsed());
            assert_eq!(alive(), before);
            drop(client);
        });
    }

    #[test]
    fn a_stop_does_not_wait_for_a_connection_that_is_still_sending_its_request() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            // It would be given a minute to finish its request. A stop
            // gives it a twentieth of a second at most, and whether it is
            // closed at once or cut off then, it is gone when the stop
            // returns.
            let bounds = Bounds {
                header_wait: Duration::from_secs(60),
                stop_grace: Duration::from_millis(50),
                ..Bounds::default()
            };
            let server = start_with(&scratch, bounds).await;

            // A whole request, so the connection is one the server is
            // serving, and then half of another.
            let mut connection = TcpStream::connect(server.endpoint()).await.unwrap();
            connection
                .write_all(b"GET /v1/descriptor HTTP/1.1\r\nHost: test\r\n\r\nGET /v1/descr")
                .await
                .unwrap();
            let mut answer = [0; 15];
            connection.read_exact(&mut answer).await.unwrap();
            assert_eq!(&answer, b"HTTP/1.1 200 OK");

            server.stop().await.unwrap();
            assert_eq!(alive(), before);
            // The server's end is closed, with or without a reset.
            let mut rest = Vec::new();
            let _ = connection.read_to_end(&mut rest).await;
        });
    }

    #[test]
    fn a_server_that_is_dropped_without_a_stop_leaves_no_transport_running() {
        watched(|| async {
            let scratch = Scratch::new();
            let server = start(&scratch).await;
            let (_to_server, from_server) = server.connect_in_memory(TokenRole::Owner);
            only_session(&server).await;

            drop(server);
            // The transport is told to go, and goes when it next runs.
            while !from_server.is_closed() {
                tokio::task::yield_now().await;
            }
        });
    }

    #[test]
    fn a_server_with_a_player_dropped_without_a_stop_leaves_no_actor_running() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            let server = Server::start_run(
                HeldDir::take(scratch.path().join("data")).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run {
                    playback: crate::PlaybackRun {
                        output: Some(crate::Output::Null { speed: 1 }),
                        ..crate::PlaybackRun::default()
                    },
                    ..Run::default()
                },
            )
            .await
            .unwrap();
            assert!(alive() > before);
            drop(server);
            while alive() > before {
                tokio::task::yield_now().await;
            }
        });
    }

    #[test]
    fn a_stop_waits_for_in_flight_work_before_closing_transcodes_and_stores() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            let server = start(&scratch).await;
            let core = Arc::clone(server.core());
            #[cfg(feature = "transcode")]
            let pool = Arc::clone(&server.transcodes.pool);
            let guard = core.enter_in_flight();

            let stop_task = tokio::spawn(server.stop());
            while !core.waiting_in_flight() {
                tokio::task::yield_now().await;
            }
            assert!(!stop_task.is_finished());
            assert!(core.with_stores(|_| ()).is_some());

            #[cfg(feature = "transcode")]
            drop(pool);
            drop(guard);
            stop_task.await.unwrap().unwrap();
            assert!(core.with_stores(|_| ()).is_none());
            assert_eq!(alive(), before);
        });
    }

    #[cfg(feature = "upnp")]
    #[test]
    fn a_stop_closes_ingress_before_external_player_teardown() {
        watched(|| async {
            let scratch = Scratch::new();
            let before = alive();
            let bounds = Bounds {
                stop_grace: Duration::from_millis(50),
                ..Bounds::default()
            };
            let server = start_with(&scratch, bounds).await;
            let endpoint = server.endpoint();
            let core = Arc::clone(server.core());
            let (_to_server, from_server) = server.connect_in_memory(TokenRole::Owner);
            only_session(&server).await;

            // Open an active renderer HTTP audio stream larger than loopback
            // socket buffers so backpressure keeps it mid-response.
            let audio_path = scratch.path().join("renderer-audio.flac");
            let audio_file = std::fs::File::create(&audio_path).unwrap();
            audio_file.set_len(6 * 1024 * 1024).unwrap();
            let (lease, path) = core.stream_tokens.publish_test_stream(audio_path, endpoint);
            let socket = TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let mut renderer = socket.connect(endpoint).await.unwrap();
            renderer
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut head = [0u8; 15];
            renderer.read_exact(&mut head).await.unwrap();
            assert_eq!(&head, b"HTTP/1.1 200 OK");

            // Pause `stop_external_players` on a thread (avoiding holding a
            // mutex guard across `.await`) so we can observe ingress closure
            // and active renderer stream preservation past `stop_grace`.
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let hold_core = Arc::clone(&core);
            let holder = std::thread::spawn(move || {
                let _hold = hold_core.hold_external_stop();
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
            entered_rx.recv().unwrap();
            let stop_task = tokio::spawn(server.stop());
            while !from_server.is_closed() {
                tokio::task::yield_now().await;
            }
            assert!(core.is_stopping());
            assert!(
                core.open_session(crate::session::SessionGrant::OWNER)
                    .is_none()
            );
            // The listener has stopped accepting new TCP connections.
            if let Ok(mut stream) = TcpStream::connect(endpoint).await {
                let _ = stream
                    .write_all(b"GET /v1/descriptor HTTP/1.1\r\nHost: test\r\n\r\n")
                    .await;
                let mut buf = [0; 16];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                assert_eq!(n, 0, "unexpected response after listener close");
            }
            // sleep: verify the active renderer stream is NOT aborted when
            // external teardown outlasts `stop_grace` (50 ms).
            tokio::time::sleep(Duration::from_millis(120)).await;
            let mut streamed = 0usize;
            let mut chunk = [0u8; 16 * 1024];
            while streamed < 3 * 1024 * 1024 {
                let n = renderer.read(&mut chunk).await.unwrap();
                assert!(
                    n > 0,
                    "renderer stream ended early after {streamed} bytes during external teardown"
                );
                streamed += n;
            }
            assert!(!stop_task.is_finished());

            let _ = release_tx.send(());
            holder.join().unwrap();
            stop_task.await.unwrap().unwrap();
            drop(lease);
            // After `close_sessions()` and `Listening::stop()`, the renderer
            // stream has been cut off rather than serving the remaining 3 MiB.
            let mut tail = Vec::new();
            let _ = renderer.read_to_end(&mut tail).await;
            assert!(streamed + tail.len() < 6 * 1024 * 1024);
            assert_eq!(alive(), before);
        });
    }

    #[cfg(not(feature = "transcode"))]
    #[test]
    fn startup_settles_stranded_transcode_jobs() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let store = ServerStore::open(
            &root.join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let boot = Id::from_bytes([1; 16]);
        let start = |cmd_seed: u8, kind: &'static str| {
            let cmd = Id::from_bytes([cmd_seed; 16]);
            store
                .start_job(
                    ritornel_engine::Command {
                        id: cmd,
                        fingerprint: ritornel_engine::Fingerprint::of("transcode.run", &[cmd_seed]),
                    },
                    "transcode.run",
                    ritornel_engine::NewJob {
                        kind,
                        dedupe_key: cmd.to_string(),
                        params_json: "{}".to_owned(),
                        target_kind: "server",
                        target: boot,
                        session: Some(Id::from_bytes([2; 16])),
                    },
                )
                .unwrap()
                .0
        };
        let cancelling_encode = start(10, crate::dispatch::ENCODE_JOB);
        store.claim_job(boot).unwrap();
        store
            .cancel_job(
                ritornel_engine::Command {
                    id: Id::from_bytes([99; 16]),
                    fingerprint: ritornel_engine::Fingerprint::of("jobs.cancel", b""),
                },
                "jobs.cancel",
                cancelling_encode.public_id,
            )
            .unwrap();
        let queued_encode = start(11, crate::dispatch::ENCODE_JOB);
        let queued_prune = start(12, crate::dispatch::PRUNE_JOB);
        let queued_scan = start(13, "library.scan");
        settle_disabled_transcode_jobs(&store).unwrap();
        assert_eq!(
            store.job(queued_scan.public_id).unwrap().unwrap().state,
            ritornel_engine::JobState::Queued
        );
        // Re-seed fresh encode/prune rows so `Server::start` itself settles them.
        let startup_encode = start(14, crate::dispatch::ENCODE_JOB);
        let startup_prune = start(15, crate::dispatch::PRUNE_JOB);
        drop(store);

        let server_root = root.clone();
        watched(move || async move {
            let server = Server::start(
                HeldDir::take(server_root).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .await
            .unwrap();
            server.stop().await.unwrap();
        });

        let store = ServerStore::open(
            &root.join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        for id in [queued_encode.public_id, startup_encode.public_id] {
            let encode = store.job(id).unwrap().unwrap();
            assert_eq!(encode.state, ritornel_engine::JobState::Failed);
            assert_eq!(
                encode.error.as_deref(),
                Some(crate::dispatch::DISABLED_TRANSCODE_REASON)
            );
        }
        let cancelled = store.job(cancelling_encode.public_id).unwrap().unwrap();
        assert_eq!(cancelled.state, ritornel_engine::JobState::Canceled);
        assert_eq!(cancelled.error, None);
        for id in [queued_prune.public_id, startup_prune.public_id] {
            let prune = store.job(id).unwrap().unwrap();
            assert_eq!(prune.state, ritornel_engine::JobState::Failed);
            assert_eq!(
                prune.error.as_deref(),
                Some(crate::dispatch::DISABLED_TRANSCODE_REASON)
            );
        }
    }

    #[cfg(feature = "media-session")]
    #[test]
    fn server_stop_cancels_stalled_audio_open_triggered_by_media_key() {
        watched(|| async {
            use std::sync::atomic::{AtomicBool, Ordering};

            use ritornel_contract::methods::{LibraryCreate, LibraryScan, SourcesAdd};
            use ritornel_contract::{
                CommandId, Event, LibraryCreateParams, OutputMode, OutputProblemReason,
                ScanStartParams, SourcesAddParams, Topic,
            };
            use ritornel_playback::{Output, OutputOpener, RenderError};

            use crate::media_session::{Controls, Key, Keys, MediaSession};

            struct NoopControls;
            impl Controls for NoopControls {
                fn set_track(
                    &mut self,
                    _: &ritornel_playback::PlayerState,
                    _: Option<&std::path::Path>,
                ) {
                }
                fn set_state(&mut self, _: &ritornel_playback::PlayerState) {}
            }

            let scratch = Scratch::new();
            let data_dir = scratch.path().join("data");
            // First run: create library, scan a track, start playing, pause, and
            // stop cleanly so the server restarts paused with a closed output.
            let first = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run {
                    playback: crate::PlaybackRun {
                        output: Some(Output::Null { speed: 100 }),
                        ..crate::PlaybackRun::default()
                    },
                    ..Run::default()
                },
            )
            .await
            .unwrap();
            let (to_server, from_server) = first.connect_in_memory(TokenRole::Owner);
            let mut client = ritornel_client::Client::over_memory(to_server, from_server);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
            let key = || ritornel_client::idempotency_key().unwrap();
            client
                .call::<LibraryCreate>(&LibraryCreateParams {
                    command_id: key().into(),
                })
                .await
                .unwrap();
            let music = scratch.path().join("album");
            std::fs::create_dir(&music).unwrap();
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/audio/a.flac"),
                music.join("one.flac"),
            )
            .unwrap();
            let source = client
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: key().into(),
                    name: "album".to_owned(),
                    path: music.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap()
                .source;
            client.subscribe(&[Topic::Jobs]).await.unwrap();
            let scan = client
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: source.source_id,
                })
                .await
                .unwrap()
                .job;
            loop {
                if let Some(Ok(Event::Jobs(e))) = client.next_event().await
                    && e.job.job_id == scan.job_id
                    && e.job.state.ended()
                {
                    break;
                }
            }
            let list = client
                .call_raw("sources.items", json!({ "path": music }))
                .await
                .unwrap();
            let track_id = list["tracks"][0]["trackId"].clone();
            client
                .call_raw(
                    "playback.play",
                    json!({
                        "commandId": CommandId::from(key()),
                        "source": { "type": "tracks", "trackIds": [track_id] },
                    }),
                )
                .await
                .unwrap();
            client
                .call_raw(
                    "playback.pause",
                    json!({ "commandId": CommandId::from(key()) }),
                )
                .await
                .unwrap();
            drop(client);
            first.stop().await.unwrap();

            // Second run: attach a stalling opener and a media session, press
            // Play via the media-key worker, and confirm Server::stop cancels
            // the audio open immediately instead of waiting for OPEN_TIMEOUT.
            let entered = Arc::new(tokio::sync::Notify::new());
            let cancelled = Arc::new(AtomicBool::new(false));
            let entered_op = Arc::clone(&entered);
            let cancelled_op = Arc::clone(&cancelled);
            let opener = OutputOpener::new(move |_, _, cancel| {
                entered_op.notify_waiters();
                if cancel.wait_timeout(Duration::from_secs(30)).unwrap() {
                    cancelled_op.store(true, Ordering::SeqCst);
                    return Err(RenderError::cancelled());
                }
                Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "opening timed out",
                ))
            });
            let server = Server::start_run(
                HeldDir::take(data_dir).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run {
                    playback: crate::PlaybackRun {
                        output: Some(Output::Null { speed: 100 }),
                        opener: Some(opener),
                        ..crate::PlaybackRun::default()
                    },
                    ..Run::default()
                },
            )
            .await
            .unwrap();

            let (keys_tx, keys_rx) = mpsc::channel();
            let session = MediaSession::start_on(
                Arc::downgrade(&server.core),
                tokio::runtime::Handle::current(),
                move |keys: Keys, _| {
                    let _ = keys_tx.send(keys);
                    Some(NoopControls)
                },
            )
            .unwrap();
            let probe = ritornel_playback::PlayerState {
                revision: 0,
                status: ritornel_playback::Status::Playing,
                current: None,
                position_ms: 0,
                duration_ms: None,
                queue_revision: 0,
                queue_length: 1,
                shuffle: false,
                repeat: ritornel_playback::Repeat::Off,
                output: (String::new(), 0, 0),
                output_mode: OutputMode::Direct,
                output_failing: None,
                volume: 1.0,
                muted: false,
                seeks: 0,
            };
            session.show(Some(&probe));
            let keys = keys_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("media session did not open controls");
            server.core.attach_media_session(session);

            let arrived = entered.notified();
            keys(Key::Play);
            tokio::time::timeout(Duration::from_secs(5), arrived)
                .await
                .expect("media key Play did not enter audio opener");

            tokio::time::timeout(Duration::from_secs(3), server.stop())
                .await
                .expect("Server::stop hung waiting on media-key audio open")
                .unwrap();
            assert!(
                cancelled.load(Ordering::SeqCst),
                "Server::stop must cancel the in-flight audio open before joining media keys"
            );
        });
    }

    #[test]
    fn a_stop_gives_phase2_a_fresh_grace_budget_after_phase1_exhausts_its_window() {
        watched(|| async {
            let scratch = Scratch::new();
            let bounds = Bounds {
                stop_grace: Duration::from_millis(120),
                ..Bounds::default()
            };
            let mut server = start_with(&scratch, bounds).await;
            let (aborted_tx, aborted_rx) = tokio::sync::oneshot::channel::<()>();
            // Stall phase-1 transport drain until `drain_by` expires and aborts it.
            server.core.spawn_transport_for_test(async move {
                let _tx = aborted_tx;
                std::future::pending::<()>().await;
            });
            // A phase-2 background task that finishes shortly after phase 1
            // exhausts `drain_by` must still get a fresh `stop_grace` window
            // rather than being aborted immediately with 0ms remaining.
            let background_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let finished = Arc::clone(&background_finished);
            server.background.spawn(async move {
                let _ = aborted_rx.await;
                // sleep: verify phase 2 gives a fresh grace window after phase 1 exhausts drain_by.
                tokio::time::sleep(Duration::from_millis(20)).await;
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
            });

            server.stop().await.unwrap();
            assert!(
                background_finished.load(std::sync::atomic::Ordering::SeqCst),
                "phase-2 background task should finish within its own fresh stop_grace window"
            );
        });
    }

    #[test]
    fn host_audio_gate_and_local_media_keys_work_in_process() {
        use ritornel_contract::methods::{
            LibraryCreate, LibraryScan, PlaybackGet, PlaybackPlay, SourcesAdd, TracksList,
        };
        use ritornel_contract::{
            Event, LibraryCreateParams, ListParams, OutputProblemReason, PlaySource,
            PlaybackGetParams, PlaybackPlayParams, PlaybackStatus, ScanStartParams,
            SourcesAddParams, Topic,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn write_wav(path: &std::path::Path, seconds: u32, period: u32) {
            let rate = 16_000_u32;
            let frames = rate * seconds;
            let data_bytes = frames * 2;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16_u32.to_le_bytes());
            wav.extend_from_slice(&1_u16.to_le_bytes());
            wav.extend_from_slice(&1_u16.to_le_bytes());
            wav.extend_from_slice(&rate.to_le_bytes());
            wav.extend_from_slice(&(rate * 2).to_le_bytes());
            wav.extend_from_slice(&2_u16.to_le_bytes());
            wav.extend_from_slice(&16_u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for i in 0..frames {
                let sample = if (i / period).is_multiple_of(2) {
                    4_000_i16
                } else {
                    -4_000_i16
                };
                wav.extend_from_slice(&sample.to_le_bytes());
            }
            std::fs::write(path, wav).unwrap();
        }

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        let music = scratch.path().join("album");
        std::fs::create_dir(&music).unwrap();
        write_wav(&music.join("01.wav"), 10, 16);
        write_wav(&music.join("02.wav"), 10, 24);

        let activates = Arc::new(AtomicUsize::new(0));
        let deactivates = Arc::new(AtomicUsize::new(0));
        let host = crate::HostAudio::new()
            .with_activate({
                let activates = Arc::clone(&activates);
                move || {
                    activates.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .with_deactivate({
                let deactivates = Arc::clone(&deactivates);
                move || {
                    deactivates.fetch_add(1, Ordering::SeqCst);
                }
            });

        watched(move || async move {
            let run = Run {
                playback: crate::PlaybackRun {
                    output: Some(crate::Output::Null { speed: 1 }),
                    host_audio: Some(host),
                    ..crate::PlaybackRun::default()
                },
                ..Run::default()
            };
            let server = Server::start_run(
                HeldDir::take(data_dir).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                run,
            )
            .await
            .unwrap();

            let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
            let mut client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();

            let key = || ritornel_client::idempotency_key().unwrap();
            client
                .call::<LibraryCreate>(&LibraryCreateParams {
                    command_id: key().into(),
                })
                .await
                .unwrap();
            let source = client
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: key().into(),
                    name: "album".to_owned(),
                    path: music.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap()
                .source;
            client.subscribe(&[Topic::Jobs]).await.unwrap();
            let scan = client
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: source.source_id,
                })
                .await
                .unwrap()
                .job;
            loop {
                if let Some(Ok(Event::Jobs(e))) = client.next_event().await
                    && e.job.job_id == scan.job_id
                    && e.job.state.ended()
                {
                    break;
                }
            }

            let tracks = client
                .call::<TracksList>(&ListParams {
                    limit: Some(10),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            let ids: Vec<_> = tracks.items.iter().map(|t| t.track_id).collect();
            assert_eq!(ids.len(), 2);

            client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks { track_ids: ids },
                    start: Some(0),
                    context: None,
                    shuffle: None,
                })
                .await
                .unwrap();
            let get = async |client: &ritornel_client::Client| -> ritornel_contract::PlaybackState {
                client
                    .call::<PlaybackGet>(&PlaybackGetParams { player_id: None })
                    .await
                    .unwrap()
            };
            assert_eq!(get(&client).await.status, PlaybackStatus::Playing);
            let first_entry = get(&client).await.entry_id.unwrap();

            // Interruption holds and pauses; in-process Pause clears resume intent.
            server.audio_hold(true);
            assert_eq!(get(&client).await.status, PlaybackStatus::Paused);
            server.local_media_key(LocalMediaKey::Pause).unwrap();
            server.audio_release(true);
            assert_eq!(get(&client).await.status, PlaybackStatus::Paused);

            // In-process Play, Next, Seek, Toggle all work without a socket.
            server.local_media_key(LocalMediaKey::Play).unwrap();
            assert_eq!(get(&client).await.status, PlaybackStatus::Playing);
            server.local_media_key(LocalMediaKey::Next).unwrap();
            assert_ne!(get(&client).await.entry_id, Some(first_entry));
            server.local_media_key(LocalMediaKey::Seek(1_000)).unwrap();
            server.local_media_key(LocalMediaKey::Toggle).unwrap();
            assert_eq!(get(&client).await.status, PlaybackStatus::Paused);

            // Media-services reset tears down output and leaves player paused with Lost.
            server.audio_reset();
            let state = get(&client).await;
            assert_eq!(state.status, PlaybackStatus::Paused);
            assert_eq!(
                state.output.problem.as_ref().and_then(|p| p.reason),
                Some(OutputProblemReason::Lost)
            );
            assert!(deactivates.load(Ordering::SeqCst) >= 1);

            // Next Play reopens fresh output.
            server.local_media_key(LocalMediaKey::Play).unwrap();
            assert_eq!(get(&client).await.status, PlaybackStatus::Playing);
            assert!(activates.load(Ordering::SeqCst) >= 2);

            drop(client);
            server.stop().await.unwrap();
        });
    }

    fn encode_rgb_png(width: u32, height: u32, rows: &[Vec<u8>]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffff_u32;
            for &byte in data {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xedb8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(12 + payload.len());
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            let mut body = Vec::with_capacity(4 + payload.len());
            body.extend_from_slice(kind);
            body.extend_from_slice(payload);
            out.extend_from_slice(&crc32(&body).to_be_bytes());
            out
        }
        let mut raw = Vec::with_capacity(rows.iter().map(Vec::len).sum());
        for row in rows {
            raw.extend_from_slice(row);
        }
        let mut s1 = 1_u32;
        let mut s2 = 0_u32;
        for &b in &raw {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        let adler = (s2 << 16) | s1;
        let mut zlib = vec![0x78, 0x01];
        let mut offset = 0_usize;
        while offset < raw.len() {
            let take = (raw.len() - offset).min(usize::from(u16::MAX));
            let is_last = offset + take == raw.len();
            let len = take as u16;
            let nlen = !len;
            zlib.push(u8::from(is_last));
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&nlen.to_le_bytes());
            zlib.extend_from_slice(&raw[offset..offset + take]);
            offset += take;
        }
        zlib.extend_from_slice(&adler.to_be_bytes());
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        png.extend_from_slice(&chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&chunk(b"IDAT", &zlib));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        png
    }

    fn solid_png(rgb: [u8; 3], side: u8) -> Vec<u8> {
        let side_usize = usize::from(side);
        let row: Vec<u8> = std::iter::once(0)
            .chain(std::iter::repeat_n(rgb, side_usize).flatten())
            .collect();
        let rows = vec![row; side_usize];
        encode_rgb_png(u32::from(side), u32::from(side), &rows)
    }

    fn split_red_blue_png(side: u32) -> Vec<u8> {
        let half = (side / 2) as usize;
        let rest = (side as usize) - half;
        let red_row: Vec<u8> = std::iter::once(0)
            .chain(std::iter::repeat_n([255, 0, 0], side as usize).flatten())
            .collect();
        let blue_row: Vec<u8> = std::iter::once(0)
            .chain(std::iter::repeat_n([0, 0, 255], side as usize).flatten())
            .collect();
        let mut rows = Vec::with_capacity(side as usize);
        rows.extend(std::iter::repeat_n(red_row, half));
        rows.extend(std::iter::repeat_n(blue_row, rest));
        encode_rgb_png(side, side, &rows)
    }

    fn write_tiny_wav(path: &std::path::Path) {
        let frames = 160_u32;
        let data_bytes = frames * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&32_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);
        std::fs::write(path, wav).unwrap();
    }

    fn image_colors_in(db_path: &std::path::Path) -> Vec<(Id, Option<(u16, u8)>)> {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT public_uuid, dominant_color FROM image ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| {
            let id = Id::from_bytes(row.get::<_, [u8; 16]>(0)?);
            let packed: Option<i64> = row.get(1)?;
            Ok((id, packed.map(|v| ((v >> 8) as u16, (v & 255) as u8))))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    async fn wait_for_fill_condition(
        passes: &mut tokio::sync::watch::Receiver<u64>,
        mut ready: impl FnMut() -> bool,
    ) {
        loop {
            if ready() {
                return;
            }
            passes
                .changed()
                .await
                .expect("color_fill_passes channel closed");
        }
    }

    #[test]
    fn background_color_fill_runs_after_scan_replace_and_skips_corrupt() {
        use ritornel_contract::methods::{LibraryCreate, LibraryScan, SourcesAdd};
        use ritornel_contract::{
            Event, LibraryCreateParams, ScanStartParams, SourcesAddParams, Topic,
        };

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        let music = scratch.path().join("music");
        std::fs::create_dir_all(music.join("Album A")).unwrap();
        std::fs::create_dir_all(music.join("Corrupt")).unwrap();
        std::fs::create_dir_all(music.join("Grey")).unwrap();
        write_tiny_wav(&music.join("Album A/01.wav"));
        write_tiny_wav(&music.join("Corrupt/01.wav"));
        write_tiny_wav(&music.join("Grey/01.wav"));
        std::fs::write(music.join("Album A/cover.png"), solid_png([210, 40, 40], 4)).unwrap();
        std::fs::write(music.join("Corrupt/cover.jpg"), b"not-an-image").unwrap();
        std::fs::write(music.join("Grey/cover.png"), solid_png([120, 120, 122], 4)).unwrap();

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
            let mut client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();

            let key = || ritornel_client::idempotency_key().unwrap();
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

            let wait_scan = async |client: &mut ritornel_client::Client, source_id| {
                let scan = client
                    .call::<LibraryScan>(&ScanStartParams {
                        command_id: key().into(),
                        source_id,
                    })
                    .await
                    .unwrap()
                    .job;
                loop {
                    if let Some(Ok(Event::Jobs(e))) = client.next_event().await
                        && e.job.job_id == scan.job_id
                        && e.job.state.ended()
                    {
                        assert_eq!(e.job.state, ritornel_contract::JobState::Succeeded);
                        break;
                    }
                }
            };

            wait_scan(&mut client, source.source_id).await;

            // Red cover has its colour stored without opening any page; corrupt
            // and grey covers stay NULL and are cached as failed / none so
            // neither loops on subsequent passes. Wait for the markers rather
            // than any pass increment, because `library.create` also wakes an
            // empty-library pass that can finish concurrently.
            let lib_db = data_dir.join("library.db");
            let covers_dir = data_dir.join("cache/covers");
            let rows = image_colors_in(&lib_db);
            assert_eq!(rows.len(), 3);
            let coloured: Vec<_> = rows.iter().filter(|(_, c)| c.is_some()).collect();
            let uncoloured: Vec<_> = rows.iter().filter(|(_, c)| c.is_none()).collect();
            assert_eq!(coloured.len(), 1);
            assert_eq!(uncoloured.len(), 2);
            let red_hue = coloured[0].1.unwrap().0;
            assert!(red_hue <= 15 || red_hue >= 345, "red_hue={red_hue}");
            wait_for_fill_condition(&mut passes, || {
                uncoloured
                    .iter()
                    .all(|(id, _)| covers_dir.join(format!("{id}.color")).is_file())
            })
            .await;
            let mut markers: Vec<String> = uncoloured
                .iter()
                .map(|(id, _)| {
                    std::fs::read_to_string(covers_dir.join(format!("{id}.color"))).unwrap()
                })
                .collect();
            markers.sort();
            assert_eq!(markers, ["failed\n", "none\n"]);

            // A second pass sees the cached markers and commits no new revisions.
            let rev_before: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            let before = *passes.borrow_and_update();
            server.core().wake_color_fill();
            passes.wait_for(|&n| n > before).await.unwrap();
            let rev_after: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rev_after, rev_before);

            // Replace Album A's cover with a larger blue PNG so walk sees the
            // size change immediately, and rescan: new image row gets blue.
            std::fs::write(music.join("Album A/cover.png"), solid_png([40, 80, 215], 8)).unwrap();
            wait_scan(&mut client, source.source_id).await;
            let rows = image_colors_in(&lib_db);
            assert_eq!(rows.len(), 4);
            let blue_hue = rows[3].1.expect("replaced cover colour stored").0;
            assert!((210..=240).contains(&blue_hue), "blue_hue={blue_hue}");

            drop(client);
            server.stop().await.unwrap();
        });
    }

    #[test]
    fn startup_color_fill_resumes_after_shutdown_and_fills_imported_portraits() {
        use ritornel_contract::methods::{ArtistsList, ImagesImport};
        use ritornel_contract::{ImportImagesParams, ListParams};

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let request = ritornel_engine::WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            request,
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 6,
            seed: 7,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (100, 140),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        // Wipe stored colours to simulate a pre-existing library at startup.
        rusqlite::Connection::open(data_dir.join("library.db"))
            .unwrap()
            .execute_batch("UPDATE image SET dominant_color = NULL;")
            .unwrap();
        let expected_count = image_colors_in(&data_dir.join("library.db")).len();
        assert!(expected_count >= 3);

        watched(move || async move {
            // Start and immediately stop: startup returns before backfill runs,
            // and shutdown interrupts cleanly.
            let first = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            assert_eq!(*first.core().color_fill_passes().borrow(), 0);
            let scan_guard = first.core().enter_scan();
            assert!(first.core().is_scanning());
            drop(scan_guard);
            assert!(!first.core().is_scanning());
            first.stop().await.unwrap();

            // Restart on the same data directory: background pass completes and
            // fills every remaining cover without any page being opened.
            let second = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = second.core().color_fill_passes();
            let lib_db = data_dir.join("library.db");
            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some())
            })
            .await;
            let filled = image_colors_in(&lib_db);
            assert_eq!(filled.len(), expected_count);
            assert!(
                filled.iter().all(|(_, c)| c.is_some()),
                "every cover must gain a colour after restart: {filled:?}"
            );

            // Import a green artist portrait (which leaves `dominant_color`
            // NULL and wakes the background fill) and confirm the pass fills
            // its colour without opening `artists.get`.
            let (out, incoming) = second.connect_in_memory(TokenRole::Owner);
            let client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
            let artists = client
                .call::<ArtistsList>(&ListParams {
                    limit: Some(10),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            let artist_name = artists
                .items
                .iter()
                .find_map(|a| a.name.as_deref())
                .expect("invented library has named artists");
            let portraits = scratch.path().join("portraits");
            let dir = portraits.join("by-name").join(artist_name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                portraits.join("index.json"),
                r#"{"format": 1, "artists": []}"#,
            )
            .unwrap();
            std::fs::write(dir.join("portrait.png"), solid_png([40, 195, 65], 6)).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                r#"{"format": 1, "chosen": {"portrait": {"file": "portrait.png", "by": "owner"}}}"#,
            )
            .unwrap();
            client
                .call::<ImagesImport>(&ImportImagesParams {
                    command_id: ritornel_client::idempotency_key().unwrap().into(),
                    name: "portraits".to_owned(),
                    path: portraits.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap();
            wait_for_fill_condition(&mut passes, || {
                let rows = image_colors_in(&lib_db);
                rows.len() == expected_count + 1 && rows.last().and_then(|(_, c)| *c).is_some()
            })
            .await;
            let after_import = image_colors_in(&lib_db);
            assert_eq!(after_import.len(), expected_count + 1);
            let green_hue = after_import
                .last()
                .and_then(|(_, c)| *c)
                .expect("imported portrait colour stored")
                .0;
            assert!((110..=150).contains(&green_hue), "green_hue={green_hue}");

            drop(client);
            second.stop().await.unwrap();
        });
    }

    #[test]
    fn background_color_fill_yields_while_scan_is_active() {
        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let request = ritornel_engine::WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            request,
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 6,
            seed: 19,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 96),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            let mut yields = server.core().color_fill_yields();
            // Let the startup pass finish on the already-coloured library so
            // the fill loop is parked waiting for a wake.
            passes.wait_for(|&n| n >= 1).await.unwrap();

            let lib_db = data_dir.join("library.db");
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();

            // Hold an active scan guard and wake the fill: it must yield
            // immediately without filling any picture or completing a pass.
            let before_passes = *passes.borrow();
            let before_yields = *yields.borrow();
            let scan_guard = server.core().enter_scan();
            server.core().wake_color_fill();
            yields.wait_for(|&n| n > before_yields).await.unwrap();
            assert_eq!(*passes.borrow(), before_passes);
            assert!(
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_none()),
                "fill must not write colours while a scan is active"
            );

            // Dropping the scan guard automatically wakes the fill, which now
            // runs to completion and populates every picture.
            drop(scan_guard);
            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some())
            })
            .await;
            assert!(
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some()),
                "fill must populate every picture once the scan finishes"
            );

            server.stop().await.unwrap();
        });
    }

    #[test]
    fn split_red_blue_png_agrees_across_scan_import_fill_page_open_and_render() {
        use ritornel_contract::methods::{
            AlbumsGet, AlbumsList, ArtistsList, ImagesImport, LibraryCreate, LibraryScan,
            SourcesAdd,
        };
        use ritornel_contract::{
            AlbumGetParams, Event, ImportImagesParams, LibraryCreateParams, ListParams,
            ScanStartParams, SourcesAddParams, Topic,
        };

        let png = split_red_blue_png(480);
        let expected = ritornel_engine::covers::color_of_bytes(&png)
            .unwrap()
            .expect("split red/blue PNG has a dominant colour");
        let scaled_64 =
            ritornel_engine::covers::scale(&ritornel_engine::covers::decode(&png).unwrap(), 64)
                .unwrap();
        let scaled_color = ritornel_engine::covers::color_of_bytes(&scaled_64).unwrap();
        assert_ne!(
            scaled_color,
            Some(expected),
            "fixture must diverge on 64 px JPEG to prove the scaled shortcut is gone"
        );
        let expected_pair = (expected.hue, expected.saturation);

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        let music = scratch.path().join("music");
        std::fs::create_dir_all(music.join("Split Album")).unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/b.flac");
        std::fs::copy(fixture, music.join("Split Album/01.flac")).unwrap();
        std::fs::write(music.join("Split Album/cover.png"), &png).unwrap();

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
            let mut client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();

            let key = || ritornel_client::idempotency_key().unwrap();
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
            let scan = client
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: source.source_id,
                })
                .await
                .unwrap()
                .job;
            loop {
                if let Some(Ok(Event::Jobs(e))) = client.next_event().await
                    && e.job.job_id == scan.job_id
                    && e.job.state.ended()
                {
                    assert_eq!(e.job.state, ritornel_contract::JobState::Succeeded);
                    break;
                }
            }

            // 1. Scan path stores the exact original colour.
            let lib_db = data_dir.join("library.db");
            let rows = image_colors_in(&lib_db);
            assert_eq!(rows.len(), 1);
            let art = rows[0].0;
            assert_eq!(rows[0].1, Some(expected_pair), "scan path disagreed");

            // 2. Render path stores the exact original colour in `.color` (even
            // when rendering at 64 px).
            let covers = ritornel_engine::covers::Covers::new(&data_dir.join("cache")).unwrap();
            let rendered = server
                .core()
                .with_library(|srv, lib| covers.render(lib, srv, art, 64))
                .unwrap()
                .unwrap();
            assert!(ritornel_engine::covers::Covers::is_complete_jpeg(
                &rendered.bytes
            ));
            assert_eq!(
                covers.cached_color(art),
                Some(Some(expected)),
                "render path disagreed"
            );

            // 3. Background fill path stores the exact original colour even
            // when `{art}-64.jpg` is already cached and `{art}.color` is absent.
            drop(client);
            server.stop().await.unwrap();
            std::fs::remove_file(data_dir.join("cache/covers").join(format!("{art}.color")))
                .unwrap();
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db)
                    .first()
                    .and_then(|(_, c)| *c)
                    .is_some()
            })
            .await;
            assert_eq!(
                image_colors_in(&lib_db)[0].1,
                Some(expected_pair),
                "background fill path disagreed"
            );
            assert_eq!(covers.cached_color(art), Some(Some(expected)));

            // 4. Page-open fallback path stores the exact original colour even
            // when `{art}-64.jpg` is cached and `{art}.color` is absent.
            let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
            let client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
            std::fs::remove_file(data_dir.join("cache/covers").join(format!("{art}.color")))
                .unwrap();
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            let albums = client
                .call::<AlbumsList>(&ListParams {
                    limit: Some(5),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            let first_album = albums.items[0].album;
            let mut page_colors = server.core().page_color_jobs();
            let before_page_colors = *page_colors.borrow();
            let first_page = client
                .call::<AlbumsGet>(&AlbumGetParams { album: first_album })
                .await
                .unwrap();
            assert_eq!(
                first_page.dominant_color, None,
                "first page open must not derive colour from cached 64 px JPEG"
            );
            tokio::time::timeout(
                Duration::from_secs(5),
                page_colors.wait_for(|&n| n > before_page_colors),
            )
            .await
            .expect("page-open fallback must run submit_color")
            .unwrap();
            assert_eq!(
                image_colors_in(&lib_db)[0].1,
                Some(expected_pair),
                "page-open fallback stored wrong colour"
            );
            let page = client
                .call::<AlbumsGet>(&AlbumGetParams { album: first_album })
                .await
                .unwrap();
            assert_eq!(page.dominant_color, Some(expected));

            // 5. Portrait import path on a fresh library stores the exact same
            // colour from the same PNG bytes.
            let portrait_dir = scratch.path().join("portrait-hub");
            std::fs::create_dir_all(&portrait_dir).unwrap();
            let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
            let servers = ServerStore::open(
                &portrait_dir.join("server.db"),
                clock.clone(),
                entropy.clone(),
            )
            .unwrap();
            let (identity, _) = servers.ensure_identity("desk").unwrap();
            let (library, _) = ritornel_engine::LibraryStore::create(
                &portrait_dir.join("library.db"),
                &identity,
                ritornel_engine::WriteRequest {
                    method: "library.create",
                    command: None,
                    client: None,
                },
                |_| String::new(),
                clock.clone(),
                entropy.clone(),
            )
            .unwrap();
            servers.claim_library(library.library_id()).unwrap();
            let plan = ritornel_engine::invent::Plan {
                albums: 1,
                seed: 3,
                root: scratch.path().join("portrait-music"),
                now_ms: 1_794_780_000_000,
                cover_sides: (64, 64),
            };
            ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
            library.close().unwrap();
            servers.close().unwrap();

            let p_server = Server::start_run(
                HeldDir::take(portrait_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let (p_out, p_in) = p_server.connect_in_memory(TokenRole::Owner);
            let p_client = ritornel_client::Client::over_memory(p_out, p_in);
            p_client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
            let artists = p_client
                .call::<ArtistsList>(&ListParams {
                    limit: Some(5),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            let artist_name = artists
                .items
                .iter()
                .find_map(|a| a.name.as_deref())
                .expect("artist name");
            let portraits = scratch.path().join("portraits");
            let dir = portraits.join("by-name").join(artist_name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                portraits.join("index.json"),
                r#"{"format": 1, "artists": []}"#,
            )
            .unwrap();
            std::fs::write(dir.join("portrait.png"), &png).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                r#"{"format": 1, "chosen": {"portrait": {"file": "portrait.png", "by": "owner"}}}"#,
            )
            .unwrap();
            let mut p_passes = p_server.core().color_fill_passes();
            p_client
                .call::<ImagesImport>(&ImportImagesParams {
                    command_id: key().into(),
                    name: "portraits".to_owned(),
                    path: portraits.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap();
            let read_portrait_color = || -> Option<i64> {
                rusqlite::Connection::open(portrait_dir.join("library.db"))
                    .unwrap()
                    .query_row(
                        "SELECT p.dominant_color FROM artist_image ap
                         JOIN image p ON p.id = ap.image_id",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            wait_for_fill_condition(&mut p_passes, || read_portrait_color().is_some()).await;
            assert_eq!(
                read_portrait_color(),
                Some(ritornel_engine::covers::pack_color(expected)),
                "portrait import path disagreed"
            );

            drop(p_client);
            p_server.stop().await.unwrap();
            drop(client);
            server.stop().await.unwrap();
        });
    }

    #[test]
    fn background_color_fill_commits_rarely_while_paging_wall_and_remote_query_succeed() {
        use ritornel_contract::methods::{
            AlbumsList, LinkInvite, LinkManage, PlaybackPlay, QueueWindow, TracksList,
        };
        use ritornel_contract::{
            ErrorCode, LinkInviteParams, LinkManageParams, ListParams, PlaySource,
            PlaybackPlayParams, QueryCollection, QueueWindowParams, SecretUrl, SortKey,
        };

        let scratch = Scratch::new();
        let hub_dir = scratch.path().join("hub");
        let desk_dir = scratch.path().join("desk");
        std::fs::create_dir_all(&hub_dir).unwrap();
        std::fs::create_dir_all(&desk_dir).unwrap();

        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&hub_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("hub").unwrap();
        let (library, _) = ritornel_engine::LibraryStore::create(
            &hub_dir.join("library.db"),
            &identity,
            ritornel_engine::WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        // ~200 albums gives ~200 distinct covers (13+ fill pages of 16) and
        // > 1,500 tracks (multiple `MAX_PAGE_ROWS` remote query pages).
        let plan = ritornel_engine::invent::Plan {
            albums: 200,
            seed: 42,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 64),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        let total_images = image_colors_in(&hub_dir.join("library.db")).len();
        assert!(
            total_images >= 150,
            "expected hundreds of covers, got {total_images}"
        );

        watched(move || async move {
            let hub = Server::start_run(
                HeldDir::take(hub_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let desk = Server::start_run(
                HeldDir::take(desk_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run {
                    playback: crate::PlaybackRun {
                        output: Some(crate::Output::Null { speed: 100 }),
                        ..crate::PlaybackRun::default()
                    },
                    ..Run::default()
                },
            )
            .await
            .unwrap();

            let hello = || {
                json!({
                    "name": "test",
                    "kind": "cli",
                    "version": "1",
                    "contractVersion": ritornel_contract::CONTRACT_VERSION,
                    "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                })
            };
            let (h_out, h_in) = hub.connect_in_memory(TokenRole::Owner);
            let hub_client = ritornel_client::Client::over_memory(h_out, h_in);
            hub_client.call_raw("server.hello", hello()).await.unwrap();
            let (d_out, d_in) = desk.connect_in_memory(TokenRole::Owner);
            let desk_client = ritornel_client::Client::over_memory(d_out, d_in);
            desk_client.call_raw("server.hello", hello()).await.unwrap();

            let key = || ritornel_client::idempotency_key().unwrap();
            let link = hub_client
                .call::<LinkInvite>(&LinkInviteParams {
                    routes: vec![hub.endpoint().to_string()],
                    ..Default::default()
                })
                .await
                .unwrap()
                .link
                .into_inner();
            let join_params = LinkManageParams::Join {
                command_id: key().into(),
                link: SecretUrl::new(link),
            };
            loop {
                match desk_client.call::<LinkManage>(&join_params).await {
                    Err(ritornel_client::Error::Call(late))
                        if late.kind() == ErrorCode::Unavailable
                            && late.message.ends_with("it did not answer in time") => {}
                    answer => {
                        answer.unwrap();
                        break;
                    }
                }
            }

            // Pick a track on a later page so `query_from_hub` must paginate
            // across multiple `tracks.list` pages sorted by Plays.
            let sample_tracks = hub_client
                .call::<TracksList>(&ListParams {
                    sort: Some(SortKey::Plays),
                    offset: 600,
                    limit: Some(1),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            assert!(
                sample_tracks.total > 600,
                "need > 600 tracks for multi-page remote query, got {}",
                sample_tracks.total
            );
            let target_track = sample_tracks.items[0].track_id;

            // Wait for the empty startup pass, then wipe all stored colours so
            // the background fill sweeps all ~200 images concurrently with the
            // plays-sorted wall paging and remote playback query.
            let mut passes = hub.core().color_fill_passes();
            passes.wait_for(|&n| n >= 1).await.unwrap();
            let lib_db = hub_dir.join("library.db");
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            let color_commits = || -> i64 {
                rusqlite::Connection::open(&lib_db)
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM library_revision WHERE method = 'image.color'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            let commits_before = color_commits();
            let rev_before: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            let started = std::time::Instant::now();
            hub.core().wake_color_fill();

            // Concurrently page the plays-sorted album wall and execute a
            // remote plays-sorted playback query from the satellite.
            let wall_future = async {
                let mut retries = 0_usize;
                'wall: loop {
                    let mut offset = 0_u64;
                    let mut snap: Option<u64> = None;
                    loop {
                        let page = hub_client
                            .call::<AlbumsList>(&ListParams {
                                sort: Some(SortKey::Plays),
                                offset,
                                limit: Some(25),
                                ..ListParams::default()
                            })
                            .await
                            .unwrap();
                        if snap.is_some_and(|rev| page.library_revision != rev) {
                            retries += 1;
                            assert!(retries <= 2, "wall discarded too many times: {retries}");
                            continue 'wall;
                        }
                        snap.get_or_insert(page.library_revision);
                        offset += page.items.len() as u64;
                        if offset >= page.total || page.items.is_empty() {
                            break 'wall;
                        }
                    }
                }
            };
            let remote_future = async {
                desk_client
                    .call::<PlaybackPlay>(&PlaybackPlayParams {
                        player_id: None,
                        command_id: key().into(),
                        source: PlaySource::Query {
                            collection: QueryCollection::Tracks,
                            sort: Some(SortKey::Plays),
                            filter: None,
                            text: None,
                            start_track_id: Some(target_track),
                        },
                        start: None,
                        context: None,
                        shuffle: Some(false),
                    })
                    .await
                    .unwrap();
                let window = desk_client
                    .call::<QueueWindow>(&QueueWindowParams {
                        player_id: None,
                        offset: 0,
                        limit: Some(10),
                        order: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(window.total, sample_tracks.total);
            };
            tokio::join!(wall_future, remote_future);

            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some())
            })
            .await;
            let elapsed = started.elapsed();

            let filled = image_colors_in(&lib_db);
            assert_eq!(filled.len(), total_images);
            assert!(
                filled.iter().all(|(_, c)| c.is_some()),
                "every cover must be filled"
            );
            let added_commits = color_commits() - commits_before;
            let max_expected_commits = 1 + i64::try_from(elapsed.as_secs() / 10).unwrap_or(0) + 1;
            assert!(
                added_commits >= 1 && added_commits <= max_expected_commits,
                "expected <= {max_expected_commits} image.color commits in {elapsed:?}, \
                 got {added_commits}"
            );
            let rev_after: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            let rev_delta = rev_after - rev_before;
            assert!(
                rev_delta <= max_expected_commits + 2,
                "library_revision moved too many times ({rev_delta}) during fill"
            );

            drop(desk_client);
            drop(hub_client);
            desk.stop().await.unwrap();
            hub.stop().await.unwrap();
        });
    }

    #[test]
    fn auto_import_unchanged_portrait_folder_wakes_fill_silently() {
        use ritornel_contract::methods::{ArtistsList, ImagesImport};
        use ritornel_contract::{AutoTrigger, ImportImagesParams, ListParams, Topic};

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            ritornel_engine::WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 2,
            seed: 23,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 64),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        let red_png = solid_png([210, 35, 35], 8);
        let expected = ritornel_engine::covers::color_of_bytes(&red_png)
            .unwrap()
            .unwrap();
        let expected_packed = ritornel_engine::covers::pack_color(expected);

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            passes.wait_for(|&n| n >= 1).await.unwrap();

            let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
            let mut client = ritornel_client::Client::over_memory(out, incoming);
            client
                .call_raw(
                    "server.hello",
                    json!({
                        "name": "test",
                        "kind": "cli",
                        "version": "1",
                        "contractVersion": ritornel_contract::CONTRACT_VERSION,
                        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
                    }),
                )
                .await
                .unwrap();
            let artists = client
                .call::<ArtistsList>(&ListParams {
                    limit: Some(5),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            let artist_name = artists
                .items
                .iter()
                .find_map(|a| a.name.as_deref())
                .expect("artist name");
            let portraits = scratch.path().join("portraits");
            let dir = portraits.join("by-name").join(artist_name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                portraits.join("index.json"),
                r#"{"format": 1, "artists": []}"#,
            )
            .unwrap();
            std::fs::write(dir.join("portrait.png"), &red_png).unwrap();
            std::fs::write(
                dir.join("manifest.json"),
                r#"{"format": 1, "chosen": {"portrait": {"file": "portrait.png", "by": "owner"}}}"#,
            )
            .unwrap();
            client
                .call::<ImagesImport>(&ImportImagesParams {
                    command_id: ritornel_client::idempotency_key().unwrap().into(),
                    name: "portraits".to_owned(),
                    path: portraits.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap();

            let lib_db = data_dir.join("library.db");
            let portrait_row = || -> (Id, Option<i64>) {
                rusqlite::Connection::open(&lib_db)
                    .unwrap()
                    .query_row(
                        "SELECT p.public_uuid, p.dominant_color
                         FROM artist_image ap
                         JOIN image p ON p.id = ap.image_id",
                        [],
                        |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)),
                    )
                    .unwrap()
            };
            wait_for_fill_condition(&mut passes, || portrait_row().1.is_some()).await;
            let (portrait_art, initial_color) = portrait_row();
            assert_eq!(initial_color, Some(expected_packed));

            // Simulate a portrait whose source folder was offline at startup:
            // clear its stored colour and cached `.color` file, then run
            // `auto_import` on the unchanged folder.
            std::fs::remove_file(
                data_dir
                    .join("cache/covers")
                    .join(format!("{portrait_art}.color")),
            )
            .unwrap();
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            let catalog_revs = || -> (i64, i64) {
                rusqlite::Connection::open(&lib_db)
                    .unwrap()
                    .query_row(
                        "SELECT catalog_revision, projected_catalog_revision FROM library_meta",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .unwrap()
            };
            let before_revs = catalog_revs();
            client.subscribe(&[Topic::Library]).await.unwrap();
            let folder = crate::watch::Folder {
                name: "portraits".to_owned(),
                path: portraits,
                source: None,
            };
            let run = server.core().auto_import(&folder, AutoTrigger::Returned);
            assert_eq!(run.state, ritornel_contract::JobState::Succeeded);

            // `auto_import` must wake the background fill even when nothing in
            // the folder changed, restoring the colour without moving the
            // catalogue watermarks or sending any library event.
            wait_for_fill_condition(&mut passes, || portrait_row().1.is_some()).await;
            assert_eq!(portrait_row().1, Some(expected_packed));
            assert_eq!(catalog_revs(), before_revs);
            assert!(
                tokio::time::timeout(Duration::from_millis(50), client.next_event())
                    .await
                    .is_err(),
                "unchanged portrait refresh + colour fill must emit no library event"
            );

            drop(client);
            server.stop().await.unwrap();
        });
    }

    #[test]
    fn startup_color_fill_commits_cached_color_files_without_reading_sources() {
        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        let music_root = scratch.path().join("music");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            ritornel_engine::WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 5,
            seed: 31,
            root: music_root.clone(),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 64),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        let lib_db = data_dir.join("library.db");
        let expected = image_colors_in(&lib_db);
        assert!(expected.len() >= 3);
        assert!(expected.iter().all(|(_, c)| c.is_some()));

        // Pre-populate `.color` files on disk, wipe `dominant_color = NULL`,
        // and delete the entire music root so decoding from sources is
        // impossible: startup fill must commit every colour from `.color` alone.
        let covers_dir = data_dir.join("cache/covers");
        std::fs::create_dir_all(&covers_dir).unwrap();
        for (art, color) in &expected {
            let (hue, sat) = color.unwrap();
            std::fs::write(
                covers_dir.join(format!("{art}.color")),
                format!("{hue} {sat}\n"),
            )
            .unwrap();
        }
        std::fs::remove_dir_all(&music_root).unwrap();
        rusqlite::Connection::open(&lib_db)
            .unwrap()
            .execute_batch("UPDATE image SET dominant_color = NULL;")
            .unwrap();

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some())
            })
            .await;
            assert_eq!(image_colors_in(&lib_db), expected);
            server.stop().await.unwrap();
        });
    }

    #[test]
    fn background_color_fill_marks_worker_panic_failed_and_skips_it() {
        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            ritornel_engine::WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 4,
            seed: 41,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 64),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        let lib_db = data_dir.join("library.db");
        let rows = image_colors_in(&lib_db);
        assert!(rows.len() >= 3);
        let bad_art = rows[0].0;

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            passes.wait_for(|&n| n >= 1).await.unwrap();

            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            server
                .core()
                .set_color_fill_hook(Some(crate::dispatch::ColorFillHook::PanicOn(bad_art)));
            server.core().wake_color_fill();

            let failed_marker = data_dir
                .join("cache/covers")
                .join(format!("{bad_art}.color"));
            wait_for_fill_condition(&mut passes, || {
                failed_marker.is_file()
                    && image_colors_in(&lib_db)
                        .iter()
                        .filter(|(id, _)| *id != bad_art)
                        .all(|(_, c)| c.is_some())
            })
            .await;
            assert_eq!(std::fs::read_to_string(&failed_marker).unwrap(), "failed\n");
            let after = image_colors_in(&lib_db);
            assert_eq!(after[0].1, None);
            assert!(after[1..].iter().all(|(_, c)| c.is_some()));

            // Second pass sees the `failed` marker and skips without panicking
            // or advancing `library_meta.rev`.
            let rev_before: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            let before = *passes.borrow_and_update();
            server.core().wake_color_fill();
            passes.wait_for(|&n| n > before).await.unwrap();
            let rev_after: i64 = rusqlite::Connection::open(&lib_db)
                .unwrap()
                .query_row("SELECT rev FROM library_meta", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rev_after, rev_before);

            server.stop().await.unwrap();
        });
    }

    #[test]
    fn background_color_fill_yields_mid_page_and_flushes_on_scan_or_shutdown() {
        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let servers =
            ServerStore::open(&data_dir.join("server.db"), clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) = ritornel_engine::LibraryStore::create(
            &data_dir.join("library.db"),
            &identity,
            ritornel_engine::WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        servers.claim_library(library.library_id()).unwrap();
        let plan = ritornel_engine::invent::Plan {
            albums: 6,
            seed: 53,
            root: scratch.path().join("music"),
            now_ms: 1_794_780_000_000,
            cover_sides: (64, 64),
        };
        ritornel_engine::invent::seed(&library, &servers, &plan, |_, _| {}).unwrap();
        library.close().unwrap();
        servers.close().unwrap();

        let lib_db = data_dir.join("library.db");
        let total = image_colors_in(&lib_db).len();
        assert!(
            (4..=16).contains(&total),
            "need one page of images, got {total}"
        );

        watched(move || async move {
            let server = Server::start_run(
                HeldDir::take(data_dir.clone()).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                Run::default(),
            )
            .await
            .unwrap();
            let mut passes = server.core().color_fill_passes();
            let mut yields = server.core().color_fill_yields();
            passes.wait_for(|&n| n >= 1).await.unwrap();

            // 1. Mid-page scan yield: after the first picture in the page is
            // measured, a scan starts; the fill must yield before picture 2 and
            // flush the 1 accumulated colour to `library.db`.
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            server.core().set_color_fill_hook(Some(
                crate::dispatch::ColorFillHook::ScanAfterFirst { fired: false },
            ));
            let before_yields = *yields.borrow_and_update();
            server.core().wake_color_fill();
            yields.wait_for(|&n| n > before_yields).await.unwrap();
            let decoded_files = std::fs::read_dir(data_dir.join("cache/covers"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".color"))
                .count();
            assert_eq!(
                decoded_files, 1,
                "mid-page scan check must stop after the first picture"
            );
            let flushed_in_db = image_colors_in(&lib_db)
                .into_iter()
                .filter(|(_, c)| c.is_some())
                .count();
            assert_eq!(
                flushed_in_db, 1,
                "mid-page scan yield must flush the 1 measured colour to library.db"
            );
            server.core().set_color_fill_hook(None);
            server.core().release_test_scan();
            wait_for_fill_condition(&mut passes, || {
                image_colors_in(&lib_db).iter().all(|(_, c)| c.is_some())
            })
            .await;

            // 2. Flush on shutdown: clear `.color` cache and `dominant_color`,
            // trigger shutdown right after picture 1 is measured, and confirm
            // `stop()` flushes picture 1 into `library.db` before closing.
            for entry in std::fs::read_dir(data_dir.join("cache/covers")).unwrap() {
                let _ = std::fs::remove_file(entry.unwrap().path());
            }
            rusqlite::Connection::open(&lib_db)
                .unwrap()
                .execute_batch("UPDATE image SET dominant_color = NULL;")
                .unwrap();
            let mut shutdown = server.core().shutdown_signal();
            server.core().set_color_fill_hook(Some(
                crate::dispatch::ColorFillHook::ShutdownAfterFirst { fired: false },
            ));
            server.core().wake_color_fill();
            shutdown.wait_for(|&stopping| stopping).await.unwrap();
            server.stop().await.unwrap();

            let colored_after_shutdown = image_colors_in(&lib_db)
                .into_iter()
                .filter(|(_, c)| c.is_some())
                .count();
            assert_eq!(
                colored_after_shutdown, 1,
                "shutdown must flush the 1 measured colour before closing"
            );
        });
    }
}
