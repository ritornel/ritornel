//! What the Settings window shows, read from the server, and what it asks
//! the server to do. Every change is a command of the contract, with a key
//! of its own; nothing is kept here that the server does not hold.
//!
//! It reads everything again each time a connection is ready, and follows
//! the `jobs` topic for scans and imports as they run. It talks through the
//! app's one connection (`link.rs`), as the main window does.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AnyWindowHandle, AppContext, Context, Entity, Subscription, Task};
use ritornel_client::{Error, idempotency_key};
use ritornel_contract::methods::{
    HealthDismiss, HistorySetTimeZones, HistoryTimeZones, ImagesFolders, ImagesImport, JobsCancel,
    JobsList, LastfmSetScrobbling, LastfmSignInFinish, LastfmSignInStart, LastfmSignOut,
    LastfmStatusCall, LastfmSync, LibraryCreate, LibraryScan, ServerStatus as StatusCall,
    SourcesAdd, SourcesList, SourcesSetWatching,
};
use ritornel_contract::{
    DismissParams, ErrorCode, Event, Id, ImageFolders, ImportImagesParams, Job, JobCancelParams,
    JobState, JobTarget, KeyParams, LastfmStatus, LastfmSyncParams, LibraryChange,
    LibraryCreateParams, LibraryCreated, Method, NoParams, OpenValue, ReceiptStatus,
    ScanStartParams, ScrobblingParams, SecretUrl, ServerRole, ServerStatus, SetTimeZonesParams,
    SignInFinishParams, Source, SourceAdded, SourcesAddParams, TimeZonePeriod, TimeZonePeriods,
    WatchingParams,
};

use crate::input::{Field, FieldEvent};
use crate::link::{CreditsChanged, Link, LinkEvent};
use crate::net::{Net, no_library};
use crate::settings::lookups::Lookups;
use crate::settings::words::{self, folder_name, is_ended};

/// The kind of job a Last.fm import is (apps/server/src/lastfm.rs).
const SYNC_JOB: &str = "lastfm.sync";

/// How long between two asks whether a sign-in is approved, as `ritornelctl` waits.
const ASK_EVERY: Duration = Duration::from_millis(3000);
/// How long a sign-in is waited for: a person who has not approved in ten minutes is not at the
/// browser.
const SIGN_IN_WAIT: Duration = Duration::from_secs(10 * 60);

/// Where a sign-in to Last.fm stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SigningIn {
    Idle,
    Waiting { approval_url: SecretUrl },
    Failed { message: String },
}

/// A group of the window, which says what went wrong in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Group {
    Record,
    Library,
    Pictures,
    Account,
    Scrobbling,
    Import,
    Zones,
    Lookups,
    Coverage,
}

/// Something being done that the window shows as under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Busy {
    Adding,
    Pictures,
    Scrobbling,
    SigningOut,
    Zones,
    Syncing,
    Watching,
    Dismissing,
    Lookups,
}

/// The zone being added, while its form is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Adding {
    pub zone: String,
    /// `YYYY-MM-DD`, or empty for "always".
    pub from: String,
    /// Add found `from` to be no day the server takes, and it has not been
    /// changed since.
    pub refused: bool,
}

/// Where the listening time zones stand: editing stays off until the list
/// has been read, so a save cannot overwrite periods Settings never saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Zones {
    Loading,
    NoLibrary,
    Failed(String),
    /// The periods, and the revision of them an edit is decided on.
    Loaded(TimeZonePeriods),
}

impl Zones {
    pub(crate) fn loaded(&self) -> Option<&[TimeZonePeriod]> {
        match self {
            Self::Loaded(zones) => Some(&zones.periods),
            Self::Loading | Self::NoLibrary | Self::Failed(_) => None,
        }
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.loaded().is_some()
    }
}

pub(crate) struct Model {
    link: Entity<Link>,
    /// The music folders, or `None` until read.
    pub sources: Option<Vec<Source>>,
    /// The newest scan of each source, by its ID.
    pub scans: HashMap<Id, Job>,
    sources_read: u64,
    pub(super) lookups: Lookups,
    _matches: Subscription,
    pub pictures: Option<ImageFolders>,
    pub lastfm: Option<LastfmStatus>,
    pub zones: Zones,
    zones_read: u64,
    pub status: Option<ServerStatus>,
    /// Count the reads of the picture folders, the account and the status,
    /// and the changes made to them here since: a read that answers after
    /// a newer read or change has landed is dropped, so it cannot undo a
    /// switch just turned.
    pictures_read: u64,
    lastfm_read: u64,
    status_read: u64,
    /// The data directory, as this app looks in it.
    pub data_dir: Option<PathBuf>,
    pub signing_in: SigningIn,
    /// What is under way, keyed to the operation that started it.
    busy: HashMap<Busy, u64>,
    busy_op: u64,
    /// What went wrong last, by the group it went wrong in.
    pub problems: HashMap<Group, String>,
    /// The zone chosen in the list, for the − button.
    pub chosen: Option<usize>,
    /// The zone being added, while its form is open.
    pub adding: Option<Adding>,
    /// The form's date, typed into, which `adding.from` follows.
    pub date: Entity<Field>,
    /// The sign-in being waited for: dropping it stops the waiting.
    sign_in: Option<Task<()>>,
    /// Suppresses opening external apps (such as a browser) during scripted
    /// runs.
    pub quiet: bool,
    _link: Subscription,
    _date: Subscription,
}

/// What a group says when it is used before there is a library.
pub(crate) const NO_LIBRARY_YET: &str = "There is no library yet. Add a music folder first.";

/// The words of what went wrong, for a line under the group it went wrong in.
fn trouble(error: &Error) -> String {
    match error {
        _ if no_library(error) => NO_LIBRARY_YET.to_owned(),
        Error::Call(rpc) => rpc.message.clone(),
        other => other.to_string(),
    }
}

/// What is said of an edit of the zones that found them changed.
const ZONES_CHANGED: &str =
    "These time zones were changed somewhere else, and are shown as they are now. Try again.";

/// What is said of a date in the form the server would not take.
pub(crate) const BAD_DAY: &str = "Write the date as YYYY-MM-DD, such as 2019-06-01.";

/// What went wrong, in the words the window shows.
pub(crate) struct Trouble(pub(super) String);

impl From<Error> for Trouble {
    fn from(error: Error) -> Self {
        Self(trouble(&error))
    }
}

/// Whether the server said the name or the folder is taken, or that what an
/// edit was decided on has changed.
fn conflict(error: &Error) -> bool {
    matches!(error, Error::Call(rpc) if rpc.data.code == ErrorCode::Conflict)
}

/// A new command's key.
pub(super) fn key() -> Result<Id, Error> {
    idempotency_key()
}

/// Makes this server's library, in its own data folder, unless another
/// client has just made one.
async fn make_library(net: &Arc<Net>) -> Result<(), Error> {
    let params = LibraryCreateParams {
        command_id: (key()?).into(),
    };
    made_or_found(ask::<LibraryCreate>(net, params).await)
}

/// Whether there is a library now: the one asked for, or one another
/// client made meanwhile, which the folder goes into instead.
fn made_or_found(created: Result<LibraryCreated, Error>) -> Result<(), Error> {
    match created {
        // Refused as a library is there already: one made meanwhile, which
        // the conflict names. Any other conflict stands.
        Err(Error::Call(rpc))
            if rpc.data.code == ErrorCode::Conflict
                && rpc.data.details.contains_key("libraryId") =>
        {
            Ok(())
        }
        Err(error) => Err(error),
        Ok(_) => Ok(()),
    }
}

/// Adds a folder with `add`. On a server that holds no library, `make`,
/// when there is one, makes it first: the refusal wrote nothing, so the
/// same command is sent again.
async fn add_making_library<Added, Made>(
    params: SourcesAddParams,
    add: impl Fn(SourcesAddParams) -> Added,
    make: Option<impl FnOnce() -> Made>,
) -> Result<SourceAdded, Error>
where
    Added: Future<Output = Result<SourceAdded, Error>>,
    Made: Future<Output = Result<(), Error>>,
{
    match (add(params.clone()).await, make) {
        (Err(error), Some(make)) if no_library(&error) => {
            make().await?;
            add(params).await
        }
        (added, _) => added,
    }
}

/// Calls `M` on the connection's runtime with the default call timeout.
pub(super) fn ask<M: Method>(
    net: &Arc<Net>,
    params: M::Params,
) -> impl Future<Output = Result<M::Result, Error>> + use<M>
where
    M::Params: Send + Sync + 'static,
    M::Result: Send + 'static,
{
    ask_within::<M>(net, params, ritornel_client::Client::DEFAULT_CALL_TIMEOUT)
}

/// Calls `M` on the connection's runtime with an explicit per-call timeout.
fn ask_within<M: Method>(
    net: &Arc<Net>,
    params: M::Params,
    timeout: Duration,
) -> impl Future<Output = Result<M::Result, Error>> + use<M>
where
    M::Params: Send + Sync + 'static,
    M::Result: Send + 'static,
{
    let client = Arc::clone(&net.client);
    let handle = net
        .rt()
        .spawn(async move { client.call_with_timeout::<M>(&params, Some(timeout)).await });
    async move {
        handle
            .await
            .unwrap_or_else(|join| Err(Error::Transport(join.to_string())))
    }
}

/// Importing a large folder of artist pictures hashes and copies images on the server.
const IMPORT_PICTURES_TIMEOUT: Duration = Duration::from_secs(300);

/// Rewriting listening-history time-zone periods rebuilds derived date indexes.
/// Leaves headroom over the satellite's 120s hub wait.
const SET_ZONES_TIMEOUT: Duration = Duration::from_secs(125);

/// The source a scan job is of, or `None` for any other job.
fn scanned(job: &Job) -> Option<Id> {
    match (
        job.kind.as_str(),
        job.target.as_ref().and_then(OpenValue::known),
    ) {
        ("scan", Some(JobTarget::Source { source_id })) => Some((*source_id).into()),
        _ => None,
    }
}

/// Progress within one run of a scan, including the walk before the total is known.
fn scan_progress(job: &Job) -> (u8, bool, u64, u64, u64, u64, u64) {
    let phase = match job.state {
        JobState::Queued => 0,
        JobState::Running => 1,
        JobState::Canceling => 2,
        _ => 3,
    };
    (
        phase,
        job.total.is_some(),
        job.scan.map_or(0, |scan| scan.files),
        job.done,
        job.skipped,
        job.failed,
        job.bytes,
    )
}

/// A list is newest first. An event cannot order two jobs created in the same millisecond.
fn keep_scan(scans: &mut HashMap<Id, Job>, source: Id, job: Job, from_list: bool) -> bool {
    if let Some(kept) = scans.get(&source) {
        if job.job_id == kept.job_id {
            if scan_progress(&job) <= scan_progress(kept) {
                return false;
            }
        } else if !from_list && job.created_at_ms <= kept.created_at_ms {
            return false;
        }
    }
    scans.insert(source, job);
    true
}

impl Model {
    /// Starts reading from the app's connection, now and each time it connects again.
    pub(crate) fn new(link: Entity<Link>, quiet: bool, cx: &mut Context<Self>) -> Self {
        let matches = cx.subscribe(&link, |model: &mut Self, _, hint: &CreditsChanged, cx| {
            if hint.identification.is_some() {
                model.read_lookups(cx);
            }
        });
        let followed = cx.subscribe(&link, |model, _, event: &LinkEvent, cx| match event {
            LinkEvent::Connected(_) => {
                model.scans.clear();
                model.busy.clear();
                // What was read, and what went wrong, was the last session's.
                model.forget_reads(cx);
                model.problems.clear();
                model.sign_in = None;
                model.signing_in = SigningIn::Idle;
                model.zones = Zones::Loading;
                model.chosen = None;
                model.adding = None;
                model.read_all(cx);
                cx.notify();
            }
            // A library made since it connected can now be read, and what
            // was refused for want of one no longer stands.
            LinkEvent::Restated(net) => {
                model.problems.retain(|_, said| said != NO_LIBRARY_YET);
                if !net.can_manage_lastfm() {
                    model.sign_in = None;
                    model.signing_in = SigningIn::Idle;
                }
                model.read_all(cx);
            }
            LinkEvent::Away => {
                model.forget_reads(cx);
                model.zones = Zones::Loading;
                model.chosen = None;
                model.adding = None;
                cx.notify();
            }
            LinkEvent::Server(Event::Providers) => model.read_lookups(cx),
            LinkEvent::Server(Event::Library(event))
                if event.changed.contains(&LibraryChange::Identification) =>
            {
                model.read_lookups(cx);
            }
            LinkEvent::Server(Event::Jobs(event)) => model.heard_job(event.job.clone(), cx),
            LinkEvent::Server(Event::Discs(_)) => {}
            LinkEvent::Server(_) => cx.notify(),
        });
        let date = cx.new(|cx| {
            let mut field = Field::new("YYYY-MM-DD", cx);
            field.aria_label = "Start date".into();
            field
        });
        let typed = cx.subscribe(
            &date,
            |model: &mut Self, _, event: &FieldEvent, cx| match event {
                FieldEvent::Changed(text) => {
                    if let Some(adding) = &mut model.adding {
                        text.trim().clone_into(&mut adding.from);
                        adding.refused = false;
                    }
                    cx.notify();
                }
                FieldEvent::Entered => model.add(cx),
                FieldEvent::Escaped => {
                    model.adding = None;
                    cx.notify();
                }
                FieldEvent::Moved(_) => {}
            },
        );
        let data_dir = link.read(cx).data_dir();
        let lookups = Lookups::new(cx);
        let mut model = Self {
            link,
            sources: None,
            scans: HashMap::new(),
            lookups,
            _matches: matches,
            sources_read: 0,
            pictures: None,
            lastfm: None,
            zones: Zones::Loading,
            zones_read: 0,
            status: None,
            pictures_read: 0,
            lastfm_read: 0,
            status_read: 0,
            data_dir,
            signing_in: SigningIn::Idle,
            busy: HashMap::new(),
            busy_op: 0,
            problems: HashMap::new(),
            chosen: None,
            adding: None,
            date,
            sign_in: None,
            quiet,
            _link: followed,
            _date: typed,
        };
        cx.on_release(|model, cx| model.stop_lookups(cx)).detach();
        model.read_all(cx);
        model
    }

    pub(crate) fn is_busy(&self, what: Busy) -> bool {
        self.busy.contains_key(&what)
    }

    fn net(&self, cx: &gpui::App) -> Option<Arc<Net>> {
        self.link.read(cx).net()
    }

    fn may_change(&self, cx: &gpui::App) -> bool {
        self.net(cx).is_some_and(|net| net.changes_library)
    }

    fn may_manage_folders(&self, cx: &gpui::App) -> bool {
        self.net(cx).is_some_and(|net| net.can_manage_folders())
    }

    fn may_manage_lastfm(&self, cx: &gpui::App) -> bool {
        self.net(cx).is_some_and(|net| net.can_manage_lastfm())
    }

    /// The session's server, while there is one.
    pub(crate) fn server(&self, cx: &gpui::App) -> Option<Arc<Net>> {
        self.net(cx)
    }

    /// Whether there is a connection, whether one is being looked for, and why not.
    pub(crate) fn link<'a>(&self, cx: &'a gpui::App) -> &'a Link {
        self.link.read(cx)
    }

    /// Whether what the window is first fitted to has been read.
    pub(crate) fn ready(&self, cx: &gpui::App) -> bool {
        self.net(cx).is_some()
            && self.sources.is_some()
            && self.lastfm.is_some()
            && self.lookups.read.is_none()
    }

    pub(crate) fn read_all(&mut self, cx: &mut Context<Self>) {
        self.read_sources(cx);
        self.read_pictures(cx);
        self.read_lastfm(cx);
        self.read_zones(cx);
        self.read_status(cx);
        self.read_lookups(cx);
    }

    /// Runs `work` against the server, and hands what it found to `then`.
    fn reading<T: 'static, F>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(Arc<Net>) -> F,
        then: impl FnOnce(&mut Self, Result<T, Error>, &mut Context<Self>) + 'static,
    ) where
        F: Future<Output = Result<T, Error>> + 'static,
    {
        let Some(net) = self.net(cx) else { return };
        let work = work(Arc::clone(&net));
        cx.spawn(async move |model, cx| {
            let found = work.await;
            let _ = model.update(cx, |model, cx| {
                if model
                    .net(cx)
                    .is_some_and(|current| current.same_session(&net))
                {
                    then(model, found, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn read_sources(&mut self, cx: &mut Context<Self>) {
        self.sources_read += 1;
        let asked = self.sources_read;
        self.reading(
            cx,
            |net| {
                let (sources, jobs) = (
                    ask::<SourcesList>(&net, NoParams {}),
                    ask::<JobsList>(&net, NoParams {}),
                );
                async move { Ok((sources.await?, jobs.await?)) }
            },
            move |model, found, _| {
                if asked != model.sources_read {
                    return;
                }
                match found {
                    // Nothing to read until the first folder makes the library.
                    Err(error) if no_library(&error) => model.sources = Some(Vec::new()),
                    Ok((sources, jobs)) => {
                        model.sources = Some(sources.sources);
                        let mut seen = HashSet::new();
                        for job in jobs.jobs {
                            if let Some(source) = scanned(&job)
                                && seen.insert(source)
                            {
                                keep_scan(&mut model.scans, source, job, true);
                            }
                        }
                    }
                    Err(error) => {
                        model.problems.insert(Group::Library, trouble(&error));
                    }
                }
            },
        );
    }

    pub(crate) fn read_pictures(&mut self, cx: &mut Context<Self>) {
        self.pictures_read += 1;
        let Some(net) = self.net(cx) else { return };
        if !net.can_manage_folders() {
            self.pictures = None;
            self.problems.remove(&Group::Pictures);
            cx.notify();
            return;
        }
        let asked = self.pictures_read;
        self.reading(
            cx,
            |net| ask::<ImagesFolders>(&net, NoParams {}),
            move |model, found, _| match found {
                _ if asked != model.pictures_read => {}
                Ok(pictures) => model.pictures = Some(pictures),
                Err(error) if no_library(&error) => {
                    model.pictures = Some(ImageFolders {
                        folders: Vec::new(),
                        last_import_at_ms: None,
                        last_import: None,
                    });
                }
                Err(error) => {
                    model.problems.insert(Group::Pictures, trouble(&error));
                }
            },
        );
    }

    pub(crate) fn read_lastfm(&mut self, cx: &mut Context<Self>) {
        if self.net(cx).is_none() {
            return;
        }
        self.problems.remove(&Group::Account);
        cx.notify();
        self.lastfm_read += 1;
        let asked = self.lastfm_read;
        self.reading(
            cx,
            |net| ask::<LastfmStatusCall>(&net, NoParams {}),
            move |model, found, _| match found {
                _ if asked != model.lastfm_read => {}
                Ok(status) => model.lastfm = Some(status),
                Err(error) => {
                    model.problems.insert(Group::Account, trouble(&error));
                }
            },
        );
    }

    pub(crate) fn read_zones(&mut self, cx: &mut Context<Self>) {
        if self.net(cx).is_none() {
            return;
        }
        self.zones_read += 1;
        let asked = self.zones_read;
        self.zones = Zones::Loading;
        self.chosen = None;
        self.adding = None;
        self.problems.remove(&Group::Zones);
        cx.notify();
        self.reading(
            cx,
            |net| ask::<HistoryTimeZones>(&net, NoParams {}),
            move |model, found, _| {
                if asked != model.zones_read {
                    return;
                }
                match found {
                    Ok(zones) => {
                        model.zones = Zones::Loaded(zones);
                        model.chosen = None;
                        model.problems.remove(&Group::Zones);
                    }
                    Err(error) if no_library(&error) => {
                        model.zones = Zones::NoLibrary;
                        model.chosen = None;
                        model.adding = None;
                        model.problems.remove(&Group::Zones);
                    }
                    Err(error) => {
                        model.zones = Zones::Failed(trouble(&error));
                        model.chosen = None;
                        model.adding = None;
                        model.problems.remove(&Group::Zones);
                    }
                }
            },
        );
    }

    pub(crate) fn read_status(&mut self, cx: &mut Context<Self>) {
        self.status_read += 1;
        let asked = self.status_read;
        self.reading(
            cx,
            |net| ask::<StatusCall>(&net, NoParams {}),
            // The About section says what it has.
            move |model, found, _| {
                if let Ok(status) = found
                    && asked == model.status_read
                {
                    model.status = Some(status);
                }
            },
        );
    }

    /// The account as a change made here left it: no read before it lands after.
    fn took_lastfm(&mut self, status: LastfmStatus) {
        self.lastfm_read += 1;
        self.lastfm = Some(status);
    }

    /// The picture folders as a change made here left them.
    fn took_pictures(&mut self, pictures: ImageFolders) {
        self.pictures_read += 1;
        self.pictures = Some(pictures);
    }

    /// Changes the status as a change made here left it.
    fn took_status(&mut self, change: impl FnOnce(&mut ServerStatus)) {
        if let Some(status) = &mut self.status {
            self.status_read += 1;
            change(status);
        }
    }

    /// Forgets what was read through a session that has ended, so none of
    /// it stands for the next server if a read of it fails or is late.
    fn forget_reads(&mut self, cx: &mut Context<Self>) {
        self.lookups.forget(cx);
        self.sources = None;
        self.pictures = None;
        self.lastfm = None;
        self.status = None;
    }

    fn heard_job(&mut self, job: Job, cx: &mut Context<Self>) {
        if let Some(source) = scanned(&job) {
            let prior = self.scans.get(&source);
            let new_job = prior.is_none_or(|kept| kept.job_id != job.job_id);
            let tied = prior.is_some_and(|kept| new_job && kept.created_at_ms == job.created_at_ms);
            let ended = is_ended(&job);
            let changed = keep_scan(&mut self.scans, source, job, false);
            if tied || (changed && (new_job || ended)) {
                self.read_sources(cx);
                if ended {
                    self.read_status(cx);
                }
            }
        } else if job.kind == SYNC_JOB && is_ended(&job) {
            self.read_lastfm(cx);
            // A failed import stops the record, and one that works starts it.
            self.read_status(cx);
        } else if job.kind == SYNC_JOB
            && let Some(lastfm) = &mut self.lastfm
            && !lastfm.import.running
        {
            lastfm.import.running = true;
        }
        cx.notify();
    }

    /// Does `work`, showing `busy` meanwhile and what went wrong under
    /// `group`, and hands what it found to `then`. `true` once it has done it.
    pub(super) fn doing<T: 'static, F>(
        &mut self,
        busy: Busy,
        group: Group,
        cx: &mut Context<Self>,
        work: impl FnOnce(Arc<Net>) -> F,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) -> Task<bool>
    where
        F: Future<Output = Result<T, Trouble>> + 'static,
    {
        let Some(net) = self.net(cx) else {
            return Task::ready(false);
        };
        self.busy_op += 1;
        let op = self.busy_op;
        self.busy.insert(busy, op);
        self.problems.remove(&group);
        cx.notify();
        let work = work(Arc::clone(&net));
        cx.spawn(async move |model, cx| {
            let found = work.await;
            model
                .update(cx, |model, cx| {
                    let cleared = model.busy.get(&busy) == Some(&op);
                    if cleared {
                        model.busy.remove(&busy);
                    }
                    if model
                        .net(cx)
                        .is_none_or(|current| !current.same_session(&net))
                    {
                        if cleared {
                            cx.notify();
                        }
                        return false;
                    }
                    cx.notify();
                    match found {
                        Ok(found) => {
                            then(model, found, cx);
                            true
                        }
                        Err(Trouble(said)) => {
                            model.problems.insert(group, said);
                            false
                        }
                    }
                })
                .unwrap_or(false)
        })
    }

    /// Scans every music folder on this server. A folder being scanned carries on.
    pub(crate) fn scan_all(&mut self, cx: &mut Context<Self>) {
        if !self.may_change(cx) {
            return;
        }
        self.problems.remove(&Group::Library);
        let here: Vec<Id> = self
            .sources
            .iter()
            .flatten()
            .filter(|source| source.path.is_some())
            .map(|source| source.source_id.into())
            .collect();
        for source_id in here {
            self.reading(
                cx,
                |net| async move {
                    let params = ScanStartParams {
                        command_id: (key()?).into(),
                        source_id: source_id.into(),
                    };
                    ask::<LibraryScan>(&net, params).await
                },
                move |model, started, cx| match started {
                    Ok(started) => model.heard_job(started.job, cx),
                    Err(error) => {
                        model.problems.insert(Group::Library, trouble(&error));
                    }
                },
            );
        }
    }

    /// Stops the scans that are running. What they have done stays.
    pub(crate) fn stop_scans(&mut self, cx: &mut Context<Self>) {
        if !self.may_change(cx) {
            return;
        }
        let running: Vec<Id> = self
            .scans
            .values()
            .filter(|job| !is_ended(job))
            .map(|job| job.job_id.into())
            .collect();
        for job_id in running {
            self.reading(
                cx,
                |net| async move {
                    let params = JobCancelParams {
                        command_id: (key()?).into(),
                        job_id: job_id.into(),
                    };
                    ask::<JobsCancel>(&net, params).await
                },
                |_, _, _| {},
            );
        }
    }

    /// Asks for a folder with the system's picker, as a sheet on `window`, and adds it.
    pub(crate) fn choose_folder(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        if !self.net(cx).is_some_and(|net| net.can_add_folder()) {
            return;
        }
        cx.spawn(async move |model, cx| {
            let path = crate::platform::choose_folder(
                window,
                "Add".to_owned(),
                "Choose a folder of music for Ritornel to read. It never changes the files."
                    .to_owned(),
                cx,
            )
            .await;
            let _ = model.update(cx, |model, cx| match path {
                Ok(Some(path)) => {
                    model.add_folder(path, cx).detach();
                }
                Ok(None) => {}
                Err(error) => {
                    model.problems.insert(
                        Group::Library,
                        format!(
                            "The folder chooser failed ({error}). Try again or run ritornelctl \
                            scan with the folder path."
                        ),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Adds a folder as a source and scans it. A name the library has is
    /// given a number. On a server with no library, the first folder makes
    /// it: in the server's data folder, never in the music folder, which is
    /// only read.
    pub(crate) fn add_folder(&mut self, path: String, cx: &mut Context<Self>) -> Task<bool> {
        if !self.net(cx).is_some_and(|net| net.can_add_folder()) {
            return Task::ready(false);
        }
        let known = self
            .sources
            .iter()
            .flatten()
            .any(|source| source.path.as_deref() == Some(path.as_str()));
        self.doing(
            Busy::Adding,
            Group::Library,
            cx,
            move |net| async move {
                if known {
                    return Err(Trouble("That folder is in the library already.".to_owned()));
                }
                let base = folder_name(&path, "Music");
                let mut n = 1;
                let added = loop {
                    let name = if n == 1 {
                        base.clone()
                    } else {
                        format!("{base} {n}")
                    };
                    let params = SourcesAddParams {
                        command_id: (key()?).into(),
                        name,
                        path: path.clone(),
                    };
                    // Only a server that is linked to none makes a library of
                    // its own.
                    let makes = net.role == ServerRole::Unassigned;
                    let added = add_making_library(
                        params,
                        |params| ask::<SourcesAdd>(&net, params),
                        makes.then_some(|| make_library(&net)),
                    );
                    match added.await {
                        Ok(added) => break added.source,
                        Err(error) if conflict(&error) && n < 20 => n += 1,
                        Err(error) => return Err(error.into()),
                    }
                };
                let params = ScanStartParams {
                    command_id: (key()?).into(),
                    source_id: added.source_id,
                };
                let started = ask::<LibraryScan>(&net, params).await?;
                Ok((added, started.job))
            },
            |model, (source, job), cx| {
                model.heard_job(job, cx);
                let sources = model.sources.get_or_insert_with(Vec::new);
                if !sources.iter().any(|row| row.source_id == source.source_id) {
                    sources.push(source);
                }
                model.read_sources(cx);
            },
        )
    }

    /// Turns watching the folders for changes on or off, for this machine.
    pub(crate) fn set_watching(&mut self, on: bool, cx: &mut Context<Self>) {
        if !self.may_manage_folders(cx) {
            return;
        }
        self.doing(
            Busy::Watching,
            Group::Library,
            cx,
            move |net| async move {
                let params = WatchingParams {
                    command_id: (key()?).into(),
                    on,
                };
                Ok(ask::<SourcesSetWatching>(&net, params).await?)
            },
            |model, set, _| model.took_status(|status| status.watch = Some(set.watch)),
        )
        .detach();
    }

    /// Sets aside the scrobbles that ended unknown, withdrawn or refused so
    /// far: every scrobble note and warning.
    pub(crate) fn dismiss_record(&mut self, cx: &mut Context<Self>) {
        if !self.may_change(cx) {
            return;
        }
        self.doing(
            Busy::Dismissing,
            Group::Record,
            cx,
            move |net| async move {
                let params = DismissParams {
                    command_id: (key()?).into(),
                };
                Ok(ask::<HealthDismiss>(&net, params).await?)
            },
            |model, dismissed, _| {
                model.took_status(|status| status.record = Some(dismissed.record));
            },
        )
        .detach();
    }

    /// The picture folder on this server, if there is one: the last chosen.
    pub(crate) fn picture_folder(&self) -> Option<(String, String)> {
        self.pictures
            .as_ref()?
            .folders
            .iter()
            .rev()
            .find_map(|folder| Some((folder.name.clone(), folder.path.clone()?)))
    }

    /// Asks for the picture folder with the system's picker, and imports from it.
    pub(crate) fn choose_pictures(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) {
        if !self.may_manage_folders(cx) {
            return;
        }
        cx.spawn(async move |model, cx| {
            let path = crate::platform::choose_folder(
                window,
                "Choose".to_owned(),
                "Choose the folder of artist pictures. Ritornel reads it and never changes it."
                    .to_owned(),
                cx,
            )
            .await;
            let _ = model.update(cx, |model, cx| match path {
                Ok(Some(path)) => {
                    model.import_pictures(Some(path), cx);
                }
                Ok(None) => {}
                Err(error) => {
                    model.problems.insert(
                        Group::Pictures,
                        format!(
                            "The folder chooser failed ({error}). Try again or run \
                             ritornelctl images import with the folder path."
                        ),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Imports the portraits of the folder at `path`, by default the one there is.
    pub(crate) fn import_pictures(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        if !self.may_manage_folders(cx) {
            return;
        }
        let Some(folder) = path.or_else(|| self.picture_folder().map(|(_, path)| path)) else {
            return;
        };
        let known = self.pictures.as_ref().and_then(|pictures| {
            pictures
                .folders
                .iter()
                .find(|known| known.path.as_deref() == Some(folder.as_str()))
                .map(|known| known.name.clone())
        });
        self.doing(
            Busy::Pictures,
            Group::Pictures,
            cx,
            move |net| async move {
                let base = known
                    .clone()
                    .unwrap_or_else(|| folder_name(&folder, "Artists"));
                let mut n = 1;
                loop {
                    let name = if n == 1 || known.is_some() {
                        base.clone()
                    } else {
                        format!("{base} {n}")
                    };
                    let params = ImportImagesParams {
                        command_id: (key()?).into(),
                        name,
                        path: folder.clone(),
                    };
                    match ask_within::<ImagesImport>(&net, params, IMPORT_PICTURES_TIMEOUT).await {
                        Ok(_) => break,
                        Err(error) if conflict(&error) && known.is_none() && n < 20 => n += 1,
                        Err(error) => return Err(error.into()),
                    }
                }
                Ok(ask::<ImagesFolders>(&net, NoParams {}).await?)
            },
            |model, pictures, _| model.took_pictures(pictures),
        )
        .detach();
    }

    /// Opens an address in the browser: only `https`, and nothing while a
    /// script poses the window.
    fn open_in_browser(&self, url: &str, cx: &mut gpui::App) {
        if url.starts_with("https://") && !self.quiet {
            cx.open_url(url);
        }
    }

    /// Starts a sign-in: opens Last.fm's page and waits for it to be approved there.
    pub(crate) fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net(cx).filter(|net| net.can_manage_lastfm()) else {
            return;
        };
        self.problems.remove(&Group::Account);
        // Replacing the task stops the waiting for any sign-in before.
        self.sign_in = Some(cx.spawn(async move |model, cx| {
            let failed: Result<(), Trouble> = async {
                let started = ask::<LastfmSignInStart>(&net, NoParams {}).await?;
                let url = started.approval_url;
                model
                    .update(cx, |model, cx| {
                        model.open_in_browser(url.expose(), cx);
                        model.signing_in = SigningIn::Waiting { approval_url: url };
                        cx.notify();
                    })
                    .map_err(|_| Trouble("the window closed".to_owned()))?;
                let until = Instant::now() + SIGN_IN_WAIT;
                loop {
                    let params = SignInFinishParams {
                        command_id: (key()?).into(),
                        service_auth_id: started.service_auth_id,
                    };
                    let finished = ask::<LastfmSignInFinish>(&net, params).await?;
                    if finished.receipt.status == ReceiptStatus::Done {
                        return Ok(());
                    }
                    if Instant::now() > until {
                        return Err(Trouble(
                            "Last.fm did not hear from you in ten minutes. Sign in again \
                                when you are ready."
                                .to_owned(),
                        ));
                    }
                    cx.background_executor().timer(ASK_EVERY).await;
                }
            }
            .await;
            let _ = model.update(cx, |model, cx| {
                match failed {
                    Ok(()) => {
                        model.signing_in = SigningIn::Idle;
                        model.read_lastfm(cx);
                    }
                    Err(Trouble(message)) => {
                        model.signing_in = SigningIn::Failed { message };
                    }
                }
                model.sign_in = None;
                cx.notify();
            });
        }));
    }

    /// Stops waiting for a sign-in.
    pub(crate) fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        self.sign_in = None;
        self.signing_in = SigningIn::Idle;
        cx.notify();
    }

    /// Opens Last.fm's page for the sign-in being waited for, again.
    pub(crate) fn open_approval_again(&mut self, cx: &mut Context<Self>) {
        if let SigningIn::Waiting { approval_url } = &self.signing_in {
            let url = approval_url.expose().to_owned();
            self.open_in_browser(&url, cx);
        }
    }

    pub(crate) fn sign_out(&mut self, cx: &mut Context<Self>) {
        if !self.may_manage_lastfm(cx) {
            return;
        }
        self.doing(
            Busy::SigningOut,
            Group::Account,
            cx,
            |net| async move {
                let params = KeyParams {
                    command_id: (key()?).into(),
                };
                ask::<LastfmSignOut>(&net, params).await?;
                Ok(ask::<LastfmStatusCall>(&net, NoParams {}).await?)
            },
            |model, status, _| model.took_lastfm(status),
        )
        .detach();
    }

    pub(crate) fn set_scrobbling(&mut self, on: bool, cx: &mut Context<Self>) {
        if !self.may_manage_lastfm(cx) {
            return;
        }
        self.doing(
            Busy::Scrobbling,
            Group::Scrobbling,
            cx,
            move |net| async move {
                let params = ScrobblingParams {
                    command_id: (key()?).into(),
                    on,
                };
                ask::<LastfmSetScrobbling>(&net, params).await?;
                Ok(ask::<LastfmStatusCall>(&net, NoParams {}).await?)
            },
            |model, status, _| model.took_lastfm(status),
        )
        .detach();
    }

    /// Imports what is new in the account's history now.
    pub(crate) fn sync_now(&mut self, cx: &mut Context<Self>) {
        if !self.may_change(cx) {
            return;
        }
        self.doing(
            Busy::Syncing,
            Group::Import,
            cx,
            |net| async move {
                let params = LastfmSyncParams {
                    command_id: (key()?).into(),
                    full: false,
                };
                ask::<LastfmSync>(&net, params).await?;
                Ok(ask::<LastfmStatusCall>(&net, NoParams {}).await?)
            },
            |model, status, _| model.took_lastfm(status),
        )
        .detach();
    }

    /// Replaces the zones with `periods`, and reads back what the server keeps.
    /// Never sends a replacement unless the current list has been read, and
    /// the server takes it only while that list is still what it has. One
    /// changed somewhere else is shown as it is now instead, and the task
    /// says the zones were not saved, so a form that is open stays so.
    fn set_zones(&mut self, periods: Vec<TimeZonePeriod>, cx: &mut Context<Self>) -> Task<bool> {
        let Zones::Loaded(shown) = &self.zones else {
            return Task::ready(false);
        };
        let expected_revision = Some(shown.revision);
        self.zones_read += 1;
        let asked = self.zones_read;
        let saved = Rc::new(Cell::new(false));
        let says = Rc::clone(&saved);
        let saving = self.doing(
            Busy::Zones,
            Group::Zones,
            cx,
            move |net| async move {
                let params = SetTimeZonesParams {
                    command_id: (key()?).into(),
                    periods,
                    expected_revision,
                };
                let saved = match ask_within::<HistorySetTimeZones>(&net, params, SET_ZONES_TIMEOUT)
                    .await
                {
                    Ok(_) => true,
                    Err(error) if conflict(&error) => false,
                    Err(error) => return Err(error.into()),
                };
                let read = ask::<HistoryTimeZones>(&net, NoParams {}).await;
                Ok((saved, read.map_err(|error| trouble(&error))))
            },
            move |model, (saved, read), cx| {
                says.set(saved);
                if saved {
                    model.read_lastfm(cx);
                } else {
                    model
                        .problems
                        .insert(Group::Zones, ZONES_CHANGED.to_owned());
                }
                if asked != model.zones_read {
                    return;
                }
                match read {
                    Ok(zones) => {
                        model.zones = Zones::Loaded(zones);
                        model.chosen = None;
                    }
                    Err(reason) => {
                        model.zones = Zones::Failed(reason);
                        model.chosen = None;
                        model.adding = None;
                        model.problems.remove(&Group::Zones);
                    }
                }
            },
        );
        cx.spawn(async move |_, _| saving.await && saved.get())
    }

    /// Opens the form for a zone: the system's own, from today, or from
    /// always when it is the first.
    pub(crate) fn start_adding(&mut self, clock: &words::Clock, cx: &mut Context<Self>) {
        if !self.may_change(cx) {
            return;
        }
        let Some(zones) = self.zones.loaded() else {
            return;
        };
        if self.is_busy(Busy::Zones) {
            return;
        }
        let from = if zones.is_empty() {
            String::new()
        } else {
            words::today(clock)
        };
        // The form's own keys are not the list's: nothing chosen above it.
        self.chosen = None;
        self.adding = Some(Adding {
            zone: words::system_zone(),
            from: from.clone(),
            refused: false,
        });
        self.date.update(cx, |field, cx| field.fill(from, cx));
        cx.notify();
    }

    /// Adds the zone of the form open, and closes it once the server keeps it.
    /// A date the server would not take is said so here, and nothing is sent.
    pub(crate) fn add(&mut self, cx: &mut Context<Self>) {
        if self.is_busy(Busy::Zones) || !self.may_change(cx) {
            return;
        }
        let Some(adding) = self.adding.clone() else {
            return;
        };
        if !adding.from.is_empty() && !words::is_day(&adding.from) {
            if let Some(open) = &mut self.adding {
                open.refused = true;
            }
            cx.notify();
            return;
        }
        let Some(zones) = self.zones.loaded() else {
            return;
        };
        let period = TimeZonePeriod {
            zone_name: adding.zone,
            from_date: (!adding.from.is_empty()).then_some(adding.from),
            until_date: None,
        };
        let mut periods = zones.to_vec();
        periods.push(period);
        let added = self.set_zones(periods, cx);
        cx.spawn(async move |model, cx| {
            if added.await {
                let _ = model.update(cx, |model, cx| {
                    model.adding = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Removes the zone chosen, and lets go of it once the server has.
    pub(crate) fn remove(&mut self, cx: &mut Context<Self>) {
        if self.is_busy(Busy::Zones) || !self.may_change(cx) {
            return;
        }
        let Some(chosen) = self.chosen else { return };
        let Some(zones) = self.zones.loaded() else {
            return;
        };
        if chosen >= zones.len() {
            self.chosen = None;
            cx.notify();
            return;
        }
        let periods: Vec<TimeZonePeriod> = zones
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != chosen)
            .map(|(_, period)| period.clone())
            .collect();
        let removed = self.set_zones(periods, cx);
        cx.spawn(async move |model, cx| {
            if removed.await {
                let _ = model.update(cx, |model, cx| {
                    model.chosen = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// A model for a window, on the app's connection.
pub(crate) fn new(link: Entity<Link>, quiet: bool, cx: &mut gpui::App) -> Entity<Model> {
    cx.new(|cx| Model::new(link, quiet, cx))
}

#[cfg(test)]
#[allow(
    clippy::result_large_err,
    reason = "a fake server answers with a whole `RpcError`, as the wire carries it"
)]
mod tests {
    use ritornel_contract::{CommandId, JobId, SourceId};
    use std::cell::{Cell, RefCell};
    use std::future::ready;

    use futures::executor::block_on;
    use ritornel_contract::{ErrorReason, RpcError};
    use serde_json::json;

    use super::*;

    fn params() -> SourcesAddParams {
        SourcesAddParams {
            command_id: (Id::from_bytes([0xa1; 16])).into(),
            name: "Music".to_owned(),
            path: "/Volumes/Records/Music".to_owned(),
        }
    }

    fn refused(code: ErrorCode, reason: Option<&str>) -> Error {
        let error = RpcError::new(code, "refused");
        Error::Call(Box::new(match reason {
            Some(reason) => error.with_detail("reason", reason),
            None => error,
        }))
    }

    fn no_library_yet() -> Error {
        refused(ErrorCode::Unavailable, Some("no_library"))
    }

    fn added(params: &SourcesAddParams) -> Result<SourceAdded, Error> {
        serde_json::from_value(json!({
            "commandId": CommandId::from(params.command_id),
            "status": "done",
            "revision": 2,
            "source": {
                "sourceId": SourceId::from(Id::from_bytes([0xb2; 16])),
                "name": params.name,
                "kind": "folder",
                "path": params.path,
            },
        }))
        .map_err(|error| Error::Protocol(error.to_string()))
    }

    #[test]
    fn job_of_newer_target_is_read_and_is_no_scan_of_a_folder() {
        let job = |target| {
            serde_json::from_value::<Job>(json!({
                "jobId": JobId::from(Id::from_bytes([0x60; 16])), "kind": "scan",
                "target": target, "state": "running", "done": 0, "bytes": 0, "failed": 0,
                "skipped": 0, "createdAtMs": 1,
            }))
        };
        let source = SourceId::from(Id::from_bytes([0x40; 16]));
        let known = job(json!({ "type": "source", "sourceId": source })).ok();
        assert_eq!(known.as_ref().and_then(scanned), Some(source.into()));
        let later = job(json!({ "type": "share", "shareId": "share_1" })).ok();
        assert!(later.is_some_and(|later| scanned(&later).is_none()));
    }

    #[test]
    fn the_first_folder_makes_the_library_and_is_sent_again_as_it_was() -> Result<(), Error> {
        let library = Cell::new(false);
        let sent = RefCell::new(Vec::new());
        let answer = block_on(add_making_library(
            params(),
            |params| {
                sent.borrow_mut().push(params.clone());
                ready(if library.get() {
                    added(&params)
                } else {
                    Err(no_library_yet())
                })
            },
            Some(|| {
                library.set(true);
                ready(Ok(()))
            }),
        ))?;
        assert_eq!(
            answer.source.path.as_deref(),
            Some("/Volumes/Records/Music")
        );
        assert_eq!(*sent.borrow(), [params(), params()]);
        Ok(())
    }

    #[test]
    fn a_folder_refused_for_another_reason_makes_no_library() {
        let made = Cell::new(false);
        let make = || {
            made.set(true);
            ready(Ok(()))
        };
        // Unavailable, but not for want of a library.
        let busy = || refused(ErrorCode::Unavailable, None);
        let answer = block_on(add_making_library(
            params(),
            |_| ready(Err(busy())),
            Some(make),
        ));
        assert!(matches!(answer, Err(Error::Call(rpc)) if rpc.data.code == ErrorCode::Unavailable));
        assert!(!made.get());
    }

    #[test]
    fn a_library_that_cannot_be_made_is_said_and_the_folder_not_sent_again() {
        let sent = Cell::new(0);
        let answer = block_on(add_making_library(
            params(),
            |_| {
                sent.set(sent.get() + 1);
                ready(Err(no_library_yet()))
            },
            Some(|| ready(Err(refused(ErrorCode::Internal, None)))),
        ));
        assert!(matches!(answer, Err(Error::Call(rpc)) if rpc.data.code == ErrorCode::Internal));
        assert_eq!(sent.get(), 1);
    }

    #[test]
    fn a_server_linked_to_another_makes_no_library_of_its_own() {
        let sent = Cell::new(0);
        let answer = block_on(add_making_library(
            params(),
            |_| {
                sent.set(sent.get() + 1);
                ready(Err(no_library_yet()))
            },
            None::<fn() -> std::future::Ready<Result<(), Error>>>,
        ));
        assert!(matches!(&answer, Err(error) if no_library(error)));
        assert_eq!(sent.get(), 1);
    }

    #[test]
    fn only_a_library_another_client_made_meanwhile_will_do() {
        let theirs = Error::Call(Box::new(
            RpcError::new(
                ErrorCode::Conflict,
                "there is a library on this server already",
            )
            .with_detail("libraryId", Id::from_bytes([0xc3; 16]).to_string()),
        ));
        assert!(made_or_found(Err(theirs)).is_ok());
        // One in the data folder that another server holds is not this one's.
        assert!(made_or_found(Err(refused(ErrorCode::Conflict, None))).is_err());
        assert!(made_or_found(Err(refused(ErrorCode::Forbidden, None))).is_err());
    }

    #[test]
    fn only_wanting_a_library_reads_as_having_none() {
        assert!(no_library(&no_library_yet()));
        assert!(!no_library(&refused(ErrorCode::Unavailable, None)));
        assert!(!no_library(&refused(
            ErrorCode::Invalid,
            Some("no_library")
        )));
        assert_eq!(
            trouble(&no_library_yet()),
            "There is no library yet. Add a music folder first."
        );
    }

    #[test]
    fn a_start_reply_after_completion_leaves_the_scan_finished() -> Result<(), serde_json::Error> {
        let id = Id::from_bytes([1; 16]);
        let queued: Job = serde_json::from_value(serde_json::json!({
            "jobId": JobId::from(id), "kind": "scan", "state": "queued", "createdAtMs": 1,
            "done": 0, "failed": 0, "skipped": 0, "bytes": 0
        }))?;
        let mut scans = HashMap::new();
        let mut done = queued.clone();
        done.state = JobState::Succeeded;
        assert!(keep_scan(&mut scans, id, done, false));
        assert!(!keep_scan(&mut scans, id, queued.clone(), false));
        assert!(scans.get(&id).is_some_and(is_ended));

        let mut next = queued.clone();
        next.job_id = (Id::from_bytes([2; 16])).into();
        assert!(!keep_scan(&mut scans, id, next.clone(), false));
        assert!(keep_scan(&mut scans, id, next.clone(), true));
        assert!(!keep_scan(&mut scans, id, queued, false));
        assert_eq!(scans.get(&id), Some(&next));

        let mut walking = next;
        walking.state = JobState::Running;
        let mut reading = walking.clone();
        reading.total = Some(5);
        assert!(keep_scan(&mut scans, id, reading.clone(), false));
        assert!(!keep_scan(&mut scans, id, walking, true));
        let mut later = reading.clone();
        later.skipped = 4;
        later.failed = 1;
        assert!(keep_scan(&mut scans, id, later.clone(), false));
        assert!(!keep_scan(&mut scans, id, reading, true));
        assert_eq!(scans.get(&id), Some(&later));
        Ok(())
    }

    mod flow {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, PoisonError};
        use std::time::{Duration, Instant};

        use ritornel_contract::{
            CONTRACT_VERSION, EVENT_METHOD, Event, Frame, FreeDisk, Id, ImportSchedule, Job,
            JobState, JobTarget, LastfmStatus, LibraryCreated, LibraryStatus, Notification,
            Receipt, Request, Response, RpcError, ScanStarted, ServerInfo, ServerRole,
            ServerStatus, ServersEvent, Source, SourceAdded, SourceKind, TimeZonePeriod,
            TimeZonePeriods, TimeZonesSet, Versions, WatchStatus, WatchingParams, WatchingSet,
        };
        use serde_json::{Value, json};
        use tokio::sync::{mpsc, watch};

        use super::*;
        use crate::link::State;
        use crate::net::Net;
        use crate::settings::Section;
        use gpui::{VisualContext, px};

        /// A single-use gate that holds one RPC until a test releases it.
        #[derive(Clone)]
        struct Gate {
            tx: Arc<watch::Sender<bool>>,
            arrived: Arc<AtomicUsize>,
        }

        impl Gate {
            fn hold() -> Self {
                let (tx, _) = watch::channel(false);
                Self {
                    tx: Arc::new(tx),
                    arrived: Arc::new(AtomicUsize::new(0)),
                }
            }

            fn release(&self) {
                self.tx.send_replace(true);
            }

            fn reached(&self) -> usize {
                self.arrived.load(Ordering::SeqCst)
            }

            async fn wait(&self) {
                let mut rx = self.tx.subscribe();
                self.arrived.fetch_add(1, Ordering::SeqCst);
                let _ = rx.wait_for(|open| *open).await;
            }
        }

        #[derive(Default)]
        struct ServerState {
            has_library: bool,
            zones_error: Option<String>,
            zones: Vec<TimeZonePeriod>,
            zones_revision: u64,
            sources: Vec<Source>,
            calls: HashMap<String, usize>,
            sent_zones: Vec<Vec<TimeZonePeriod>>,
            hold_zones: Option<Gate>,
            hold_set_zones: Option<Gate>,
            /// Holds `server.status`'s answer, as it was when asked.
            hold_status: Option<Gate>,
            /// Whether the folders are watched, once set.
            watching: Option<bool>,
            /// Overrides `lastfm.status.configured` when set (defaults to `true`).
            lastfm_configured: Option<bool>,
            /// Overrides `lastfm.status.account` when `lastfm_signed_out` is true.
            lastfm_signed_out: bool,
            /// The `providers` of each `providers.set`, and the params of each
            /// `library.coverageSubjects`.
            set_providers: Vec<Value>,
            behind: Vec<Value>,
        }

        #[derive(Clone)]
        struct FakeServer {
            state: Arc<Mutex<ServerState>>,
            unanswered: Arc<AtomicUsize>,
            hold_scan: Option<Gate>,
            hold_add: Option<Gate>,
            emit_servers_on_create: bool,
        }

        impl FakeServer {
            fn new(has_library: bool) -> Self {
                Self {
                    state: Arc::new(Mutex::new(ServerState {
                        has_library,
                        ..ServerState::default()
                    })),
                    unanswered: Arc::new(AtomicUsize::new(0)),
                    hold_scan: None,
                    hold_add: None,
                    emit_servers_on_create: false,
                }
            }

            fn lock(&self) -> std::sync::MutexGuard<'_, ServerState> {
                self.state.lock().unwrap_or_else(PoisonError::into_inner)
            }

            fn asked(&self, method: &str) -> usize {
                self.lock().calls.get(method).copied().unwrap_or(0)
            }

            fn status(has_library: bool) -> ServerStatus {
                let server_id = Id::from_bytes([0x10; 16]);
                let library_id = Id::from_bytes([0x20; 16]);
                ServerStatus {
                    transcode: None,
                    server_id: server_id.into(),
                    name: "Test Server".to_owned(),
                    role: if has_library {
                        ServerRole::Hub
                    } else {
                        ServerRole::Unassigned
                    },
                    versions: Versions {
                        server: "0.1.0".to_owned(),
                        contract: CONTRACT_VERSION,
                        sqlite: "3.0".to_owned(),
                        server_schema: 1,
                        library_schema: has_library.then_some(1),
                    },
                    library: has_library.then_some(LibraryStatus {
                        library_id: library_id.into(),
                        revision: 1,
                    }),
                    free_disk: FreeDisk { data_bytes: None },
                    log_path: Some("/tmp".to_owned()),
                    watch: None,
                    backup: None,
                    record: None,
                    hub: None,
                    advertised_routes: None,
                    audio_problem: None,
                }
            }

            fn watch(on: bool) -> WatchStatus {
                WatchStatus {
                    on,
                    enabled: true,
                    off: None,
                    folders: Vec::new(),
                }
            }

            /// What `server.status` answers now.
            fn status_now(state: &ServerState) -> Result<Value, RpcError> {
                let mut status = Self::status(state.has_library);
                status.watch = state.watching.map(Self::watch);
                serde_json::to_value(status)
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))
            }

            fn connect(&self, role: ServerRole) -> (Arc<Net>, ritornel_client::EventReceiver) {
                let (send, mut calls) = mpsc::channel::<String>(64);
                let (answers, receive) = mpsc::channel::<String>(64);
                let _runtime = crate::net::rt().enter();
                let mut client = ritornel_client::Client::over_memory(send, receive);
                let events = client.take_events();
                let client = Arc::new(client);
                let fake = self.clone();
                crate::net::rt().spawn(async move {
                    while let Some(text) = calls.recv().await {
                        let Ok(Frame::Request(request)) = Frame::decode(&text) else {
                            continue;
                        };
                        fake.unanswered.fetch_add(1, Ordering::SeqCst);
                        let fake = fake.clone();
                        let answers = answers.clone();
                        // Spawn each request independently so holding one RPC
                        // (e.g. history.timeZones or library.scan) never blocks others
                        // (e.g. server.status during Link::restate).
                        tokio::spawn(async move {
                            let (outcome, extra_event) = fake.handle(&request).await;
                            if let Some(event) = extra_event {
                                let frame = Frame::Notification(Notification {
                                    method: EVENT_METHOD.to_owned(),
                                    params: serde_json::to_value(event).ok(),
                                });
                                let _ = answers.send(frame.encode()).await;
                            }
                            let frame = Frame::Response(Response {
                                id: Some(request.id),
                                outcome,
                            });
                            let _ = answers.send(frame.encode()).await;
                            fake.unanswered.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                });
                (Arc::new(Net::test_session(client, role)), events)
            }

            async fn handle(&self, request: &Request) -> (Result<Value, RpcError>, Option<Event>) {
                let (zones_gate, set_zones_gate, status_gate) = {
                    let mut state = self.lock();
                    *state.calls.entry(request.method.clone()).or_default() += 1;
                    (
                        state.hold_zones.clone(),
                        state.hold_set_zones.clone(),
                        state.hold_status.clone(),
                    )
                };
                if request.method == "server.status"
                    && let Some(gate) = status_gate
                {
                    let said = Self::status_now(&self.lock());
                    gate.wait().await;
                    return (said, None);
                }
                if request.method == "history.timeZones"
                    && let Some(gate) = zones_gate
                {
                    gate.wait().await;
                }
                if request.method == "history.setTimeZones"
                    && let Some(gate) = set_zones_gate
                {
                    gate.wait().await;
                }
                if request.method == "library.scan"
                    && let Some(gate) = &self.hold_scan
                {
                    gate.wait().await;
                }
                if request.method == "sources.add"
                    && let Some(gate) = &self.hold_add
                {
                    gate.wait().await;
                }
                let mut state = self.lock();
                let mut event = None;
                let no_lib = || {
                    RpcError::new(ErrorCode::Unavailable, "no library")
                        .with_reason(ErrorReason::NoLibrary)
                };
                let ok = |value: Result<Value, serde_json::Error>| {
                    value.map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))
                };
                let outcome = match request.method.as_str() {
                    "server.status" => Self::status_now(&state),
                    "server.hello" => {
                        let mut hub = crate::history::tests::descriptor_with_contract(
                            ServerRole::Hub,
                            CONTRACT_VERSION,
                            None,
                        );
                        hub.permissions
                            .push(ritornel_contract::Permission::ServicesConnect);
                        Ok(json!(hub))
                    }
                    "events.subscribe" => Ok(json!({"topics":["providers"]})),
                    "events.unsubscribe" => Ok(json!({"topics":[]})),
                    "providers.list" => Ok(provider_list(true)),
                    "library.coverage" => Ok(coverage()),
                    "library.coverageSubjects" => {
                        state.behind.extend(request.params.clone());
                        Ok(json!({"subjects": [], "nextCursor": "next"}))
                    }
                    "providers.set" => {
                        let params = request.params.clone().unwrap_or(Value::Null);
                        state.set_providers.extend(params.get("providers").cloned());
                        Ok(
                            json!({"commandId": params.get("commandId"), "status": "done",
                            "list": provider_list(false)}),
                        )
                    }
                    "sources.setWatching" => {
                        let params = request
                            .params
                            .clone()
                            .and_then(|raw| serde_json::from_value::<WatchingParams>(raw).ok());
                        match params {
                            Some(params) => {
                                state.watching = Some(params.on);
                                ok(serde_json::to_value(WatchingSet {
                                    receipt: Receipt::done(params.command_id, None),
                                    watch: Self::watch(params.on),
                                }))
                            }
                            None => Err(RpcError::new(ErrorCode::Invalid, "missing params")),
                        }
                    }
                    "sources.list" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else {
                            ok(serde_json::to_value(json!({ "sources": state.sources })))
                        }
                    }
                    "jobs.list" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else {
                            Ok(json!({ "jobs": [] }))
                        }
                    }
                    "images.folders" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else {
                            Ok(json!({ "folders": [] }))
                        }
                    }
                    "lastfm.status" => ok(serde_json::to_value(LastfmStatus {
                        available: true,
                        configured: state.lastfm_configured.unwrap_or(true),
                        account: (!state.lastfm_signed_out).then(|| "pat".to_owned()),
                        sign_in_again: false,
                        scrobbling_since_at_ms: None,
                        waiting_for_import_since_at_ms: None,
                        time_zones_set: !state.zones.is_empty(),
                        imported: 0,
                        import: ImportSchedule::default(),
                        deliveries: Vec::new(),
                    })),
                    "lastfm.sync" => {
                        let key = request
                            .params
                            .as_ref()
                            .and_then(|params| params.get("commandId"))
                            .and_then(|value| {
                                serde_json::from_value::<CommandId>(value.clone()).ok()
                            })
                            .unwrap_or_else(|| Id::from_bytes([0x51; 16]).into());
                        let job = Job {
                            job_id: (Id::from_bytes([0x61; 16])).into(),
                            kind: SYNC_JOB.to_owned(),
                            target: None,
                            state: JobState::Running,
                            done: 0,
                            total: None,
                            bytes: 0,
                            failed: 0,
                            skipped: 0,
                            label: None,
                            error: None,
                            created_at_ms: 1,
                            started_at_ms: Some(1),
                            finished_at_ms: None,
                            scan: None,
                            sync: None,
                        };
                        ok(serde_json::to_value(ritornel_contract::LastfmSyncStarted {
                            receipt: Receipt::accepted(key, None),
                            job,
                        }))
                    }
                    "history.timeZones" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else if let Some(message) = &state.zones_error {
                            Err(RpcError::new(ErrorCode::Unavailable, message.clone()))
                        } else {
                            ok(serde_json::to_value(TimeZonePeriods {
                                periods: state.zones.clone(),
                                revision: state.zones_revision,
                            }))
                        }
                    }
                    "history.setTimeZones" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else {
                            match request
                                .params
                                .clone()
                                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "missing params"))
                                .and_then(|raw| {
                                    serde_json::from_value::<SetTimeZonesParams>(raw).map_err(
                                        |err| RpcError::new(ErrorCode::Invalid, err.to_string()),
                                    )
                                }) {
                                Ok(params)
                                    if params
                                        .expected_revision
                                        .is_some_and(|at| at != state.zones_revision) =>
                                {
                                    Err(RpcError::new(ErrorCode::Conflict, "changed"))
                                }
                                Ok(params) => {
                                    state.zones_revision += 1;
                                    state.sent_zones.push(params.periods.clone());
                                    state.zones = params.periods;
                                    ok(serde_json::to_value(TimeZonesSet {
                                        receipt: Receipt::done(params.command_id, Some(2)),
                                        changed: 0,
                                    }))
                                }
                                Err(err) => Err(err),
                            }
                        }
                    }
                    "library.create" => {
                        let key = request
                            .params
                            .as_ref()
                            .and_then(|params| params.get("commandId"))
                            .and_then(|value| {
                                serde_json::from_value::<CommandId>(value.clone()).ok()
                            })
                            .unwrap_or_else(|| Id::from_bytes([0x30; 16]).into());
                        state.has_library = true;
                        if self.emit_servers_on_create {
                            event = Some(Event::Servers(ServersEvent {
                                server: ServerInfo {
                                    server_id: (Id::from_bytes([0x10; 16])).into(),
                                    name: "Test Server".to_owned(),
                                    role: ServerRole::Hub,
                                    is_this_server: true,
                                    reachable: true,
                                    revision: 2,
                                },
                                capabilities: Vec::new(),
                                hub_permissions: None,
                                hub_contract_version: None,
                                hub_min_contract_version: None,
                                hub_capabilities: None,
                            }));
                        }
                        ok(serde_json::to_value(LibraryCreated {
                            receipt: Receipt::done(key, Some(1)),
                            library_id: (Id::from_bytes([0x20; 16])).into(),
                        }))
                    }
                    "sources.add" => {
                        if !state.has_library {
                            Err(no_lib())
                        } else {
                            match request
                                .params
                                .clone()
                                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "missing params"))
                                .and_then(|raw| {
                                    serde_json::from_value::<SourcesAddParams>(raw).map_err(|err| {
                                        RpcError::new(ErrorCode::Invalid, err.to_string())
                                    })
                                }) {
                                Ok(params) => {
                                    let source = Source {
                                        source_id: (Id::from_bytes([0x40; 16])).into(),
                                        name: params.name,
                                        kind: SourceKind::Folder,
                                        path: Some(params.path),
                                    };
                                    state.sources.push(source.clone());
                                    ok(serde_json::to_value(SourceAdded {
                                        receipt: Receipt::done(params.command_id, Some(2)),
                                        source,
                                    }))
                                }
                                Err(err) => Err(err),
                            }
                        }
                    }
                    "library.scan" => {
                        let key = request
                            .params
                            .as_ref()
                            .and_then(|params| params.get("commandId"))
                            .and_then(|value| {
                                serde_json::from_value::<CommandId>(value.clone()).ok()
                            })
                            .unwrap_or_else(|| Id::from_bytes([0x50; 16]).into());
                        let source_id = request
                            .params
                            .as_ref()
                            .and_then(|params| params.get("sourceId"))
                            .and_then(|value| {
                                serde_json::from_value::<SourceId>(value.clone()).ok()
                            })
                            .unwrap_or_else(|| Id::from_bytes([0x40; 16]).into());
                        let job = Job {
                            job_id: (Id::from_bytes([0x60; 16])).into(),
                            kind: "scan".to_owned(),
                            target: Some(JobTarget::Source { source_id }.into()),
                            state: JobState::Running,
                            done: 0,
                            total: None,
                            bytes: 0,
                            failed: 0,
                            skipped: 0,
                            label: None,
                            error: None,
                            created_at_ms: 1,
                            started_at_ms: Some(1),
                            finished_at_ms: None,
                            scan: None,
                            sync: None,
                        };
                        ok(serde_json::to_value(ScanStarted {
                            receipt: Receipt::accepted(key, None),
                            job,
                        }))
                    }
                    _ => Err(RpcError::new(ErrorCode::Unsupported, "not in this test")),
                };
                (outcome, event)
            }
        }

        fn wait_until(
            cx: &mut gpui::TestAppContext,
            what: &str,
            mut done: impl FnMut(&mut gpui::TestAppContext) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                cx.run_until_parked();
                if done(cx) {
                    return;
                }
                assert!(Instant::now() < deadline, "never {what}");
                std::thread::yield_now();
            }
        }

        fn test_clock() -> words::Clock {
            words::Clock {
                now: 1_763_391_600_000,
                zone: jiff::tz::TimeZone::UTC,
                style: words::Style::BRITISH,
            }
        }

        fn provider_list(is_on: bool) -> Value {
            json!({
                "enabled": {"value": is_on, "setBy": "call"}, "globalPause": false,
                "providers": [{"key": "discogs", "name": "Discogs", "capabilities": ["credits"],
                    "on": {"value": true, "setBy": "default"}, "url": {"setBy": "default"},
                    "credential": {"state": "none", "setBy": "default"}, "paceMs": 1100,
                    "options": {}, "pause": false, "waits": [], "active": []}],
            })
        }

        fn coverage() -> Value {
            json!({"provisional": false, "measures": [{"measure": "covers", "unit": "release",
                "total": 12, "covered": 11, "outstanding": 1, "providers": [],
                "states": [{"state": "fetched", "count": 11}, {"state": "failed", "count": 1}]}]})
        }

        /// Settings, open on Lookups, on a server that said hello.
        fn lookups_open(
            fake: &FakeServer,
            cx: &mut gpui::TestAppContext,
        ) -> (Entity<Link>, Entity<Model>) {
            cx.executor().allow_parking();
            let role = if fake.lock().has_library {
                ServerRole::Hub
            } else {
                ServerRole::Unassigned
            };
            let (net, events) = fake.connect(role);
            let hello =
                crate::net::rt().block_on(net.client.hello(&ritornel_contract::HelloParams {
                    presence: None,
                    name: "Test".to_owned(),
                    kind: ritornel_contract::ClientKind::Desktop,
                    version: "0.1.0".to_owned(),
                    contract_version: CONTRACT_VERSION,
                    min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
                }));
            assert!(hello.is_ok());
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            model.update(cx, |m, cx| m.show_lookups(true, cx));
            (link, model)
        }

        #[gpui::test]
        fn lookups_are_read_while_shown_and_as_the_hub_hints(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (link, model) = lookups_open(&fake, cx);
            let settled = |cx: &mut gpui::TestAppContext| {
                model.read_with(cx, |m, _| m.lookups.read.is_none())
            };
            let hint = |cx: &mut gpui::TestAppContext| {
                link.update(cx, |_, cx| cx.emit(LinkEvent::Server(Event::Providers)));
            };
            wait_until(cx, "first read", settled);
            assert_eq!(fake.asked("providers.list"), 1);
            assert_eq!(fake.asked("events.subscribe"), 1);
            assert!(model.read_with(cx, |m, _| m.lookups.coverage.is_some()));
            hint(cx);
            wait_until(cx, "hint", settled);
            link.update(cx, |_, cx| {
                cx.emit(CreditsChanged {
                    identification: Some(2),
                })
            });
            wait_until(cx, "match hint", settled);
            assert_eq!(fake.asked("library.coverage"), 3);
            model.update(cx, |m, cx| m.show_lookups(false, cx));
            hint(cx);
            wait_until(cx, "closed section", settled);
            assert_eq!(fake.asked("library.coverage"), 3);
            model.update(cx, |m, cx| m.show_lookups(true, cx));
            wait_until(cx, "reopened section", settled);
            assert_eq!(fake.asked("events.unsubscribe"), 1);
            assert_eq!(fake.asked("events.subscribe"), 2);
            assert_eq!(fake.asked("providers.list"), 4);
            cx.update(|_| drop(model));
            wait_until(cx, "Settings closed", |_| {
                fake.asked("events.unsubscribe") == 2
            });
        }

        #[gpui::test]
        fn lookups_of_a_library_not_made_yet_are_not_read(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(false);
            let (_link, model) = lookups_open(&fake, cx);
            wait_until(cx, "status", |cx| {
                model.read_with(cx, |m, _| m.status.is_some())
            });
            assert_eq!(fake.asked("providers.list"), 0);
            assert_eq!(fake.asked("events.subscribe"), 0);
        }

        #[gpui::test]
        fn token_is_sent_once_and_leaves_the_field(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (_link, model) = lookups_open(&fake, cx);
            wait_until(cx, "first read", |cx| {
                model.read_with(cx, |m, _| m.lookups.list.is_some())
            });
            let field = model.update(cx, |m, cx| {
                m.type_token(Some("discogs".to_owned()), cx);
                m.lookups.token.clone()
            });
            field.update(cx, |field, cx| field.fill(" invented ", cx));
            model.update(cx, |m, cx| {
                m.save_token(cx);
                m.save_token(cx);
            });
            wait_until(cx, "token saved", |cx| {
                model.read_with(cx, |m, _| m.lookups.typing.is_none())
            });
            let sent = fake.lock().set_providers.clone();
            let token = json!([{"key": "discogs", "credential": "invented"}]);
            assert_eq!(sent, [token]);
            assert_eq!(field.read_with(cx, |field, _| field.text().clone()), "");
        }

        /// A control in a switch's row lies over the layer that turns the switch.
        #[gpui::test]
        fn token_button_opens_the_field_and_turns_no_switch(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (_link, model) = lookups_open(&fake, cx);
            wait_until(cx, "first read", |cx| {
                model.read_with(cx, |m, _| m.lookups.list.is_some())
            });
            let shown = model.clone();
            let (_, cx) = cx.add_window_view(|_, _| LookupsHost(shown));
            let button = cx.debug_bounds("control-provider-discogs");
            let button = button.unwrap_or_else(|| unreachable!("the token button is drawn"));
            // The first of the two is the token's, and the other the pause.
            let token = button.center() - gpui::point(button.size.width / 4., gpui::px(0.));
            cx.simulate_click(token, gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(
                model.read_with(cx, |m, _| m.lookups.typing.clone()),
                Some("discogs".to_owned())
            );
            assert_eq!(fake.asked("providers.set"), 0);
            let switch = gpui::point(button.right() + gpui::px(30.), button.center().y);
            cx.simulate_click(switch, gpui::Modifiers::none());
            wait_until(cx, "the switch turned", |_| {
                !fake.lock().set_providers.is_empty()
            });
            let sent = fake.lock().set_providers.clone();
            assert_eq!(sent, [json!([{"key": "discogs", "on": false}])]);
        }

        struct LookupsHost(Entity<Model>);

        impl gpui::Render for LookupsHost {
            fn render(
                &mut self,
                window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl gpui::IntoElement {
                use gpui::{ParentElement as _, Styled as _};
                let model = self.0.read(cx);
                gpui::div()
                    .w(gpui::px(640.))
                    .child(super::super::super::lookups::render(
                        model,
                        &self.0,
                        &test_clock(),
                        window,
                        cx,
                    ))
            }
        }

        #[gpui::test]
        fn count_opens_a_page_of_what_is_behind_it(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (_link, model) = lookups_open(&fake, cx);
            // As it ends the page is read again, which could be asked for after the next one.
            wait_until(cx, "first read", |cx| {
                model.read_with(cx, |m, _| m.lookups.read.is_none())
            });
            let asked = |cx: &mut gpui::TestAppContext, cursor: Value| {
                wait_until(cx, "page", |_| {
                    let state = fake.lock();
                    state.behind.last().is_some_and(|params| {
                        params["cursor"] == cursor && params["state"] == "failed"
                    })
                });
                wait_until(cx, "page read", |cx| {
                    model.read_with(cx, |m, _| {
                        let behind = m.lookups.behind.as_ref();
                        behind.is_some_and(|behind| behind.page.is_some())
                    })
                });
            };
            model.update(cx, |m, cx| {
                m.open_measure(Some(ritornel_contract::CoverageMeasure::Covers), cx);
                m.open_state(ritornel_contract::CoverageState::Failed, cx);
            });
            asked(cx, Value::Null);
            model.update(cx, |m, cx| m.turn_page(true, cx));
            asked(cx, json!("next"));
            model.update(cx, |m, cx| m.turn_page(false, cx));
            asked(cx, Value::Null);
        }

        fn period(zone: &str, from: Option<&str>) -> TimeZonePeriod {
            TimeZonePeriod {
                zone_name: zone.to_owned(),
                from_date: from.map(str::to_owned),
                until_date: None,
            }
        }

        #[gpui::test]
        fn saving_before_zones_load_never_replaces_them(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let gate = Gate::hold();
            let fake = FakeServer::new(true);
            fake.lock().hold_zones = Some(gate.clone());
            fake.lock().zones = vec![period("Europe/London", None)];

            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            // Wait until history.timeZones is in flight and other initial reads finished.
            wait_until(cx, "started reading zones", |cx| {
                gate.reached() == 1 && model.read_with(cx, |m, _| m.lastfm.is_some())
            });
            assert_eq!(model.read_with(cx, |m, _| m.zones.clone()), Zones::Loading);

            // Editing is refused while loading: start_adding stays closed,
            // and even a forced add/remove sends no replacement.
            let clock = test_clock();
            model.update(cx, |model, cx| {
                model.start_adding(&clock, cx);
                assert!(model.adding.is_none());
                model.adding = Some(Adding {
                    zone: "Asia/Tokyo".to_owned(),
                    from: "2026-11-17".to_owned(),
                    refused: false,
                });
                model.add(cx);
                model.chosen = Some(0);
                model.remove(cx);
            });
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);

            // Once the initial read finishes, adding preserves the server's periods.
            gate.release();
            wait_until(cx, "loaded zones", |cx| {
                model.read_with(cx, |m, _| {
                    m.zones.loaded() == Some(&vec![period("Europe/London", None)][..])
                })
            });
            model.update(cx, |model, cx| {
                model.adding = Some(Adding {
                    zone: "Asia/Tokyo".to_owned(),
                    from: "2026-11-17".to_owned(),
                    refused: false,
                });
                model.add(cx);
            });
            wait_until(cx, "saved added zone", |cx| {
                fake.asked("history.setTimeZones") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Zones) && m.adding.is_none())
            });
            assert_eq!(
                fake.lock().sent_zones,
                vec![vec![
                    period("Europe/London", None),
                    period("Asia/Tokyo", Some("2026-11-17")),
                ]]
            );
        }

        #[gpui::test]
        fn a_failed_zones_read_blocks_edits_until_retry_succeeds(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("America/New_York", None)];
            fake.lock().zones_error = Some("Studio Mac does not answer".to_owned());

            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            wait_until(cx, "recorded zones failure", |cx| {
                model.read_with(cx, |m, _| {
                    m.zones == Zones::Failed("Studio Mac does not answer".to_owned())
                })
            });
            assert!(model.read_with(cx, |m, _| !m.problems.contains_key(&Group::Zones)));

            // No edit can send a replacement after a failed read.
            let clock = test_clock();
            model.update(cx, |model, cx| {
                model.start_adding(&clock, cx);
                assert!(model.adding.is_none());
                model.adding = Some(Adding {
                    zone: "Europe/Berlin".to_owned(),
                    from: String::new(),
                    refused: false,
                });
                model.add(cx);
                model.chosen = Some(0);
                model.remove(cx);
            });
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);

            // Retrying transitions through Loading and enables editing once loaded.
            fake.lock().zones_error = None;
            model.update(cx, |model, cx| {
                model.read_zones(cx);
                assert_eq!(model.zones, Zones::Loading);
            });
            wait_until(cx, "reloaded zones after retry", |cx| {
                model.read_with(cx, |m, _| {
                    m.zones.loaded() == Some(&vec![period("America/New_York", None)][..])
                })
            });
            model.update(cx, |model, cx| {
                model.start_adding(&clock, cx);
                assert!(model.adding.is_some());
                model.adding = Some(Adding {
                    zone: "Europe/Berlin".to_owned(),
                    from: "2026-11-17".to_owned(),
                    refused: false,
                });
                model.add(cx);
            });
            wait_until(cx, "saved zone after retry", |cx| {
                fake.asked("history.setTimeZones") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Zones) && m.adding.is_none())
            });
            assert_eq!(
                fake.lock().sent_zones,
                vec![vec![
                    period("America/New_York", None),
                    period("Europe/Berlin", Some("2026-11-17")),
                ]]
            );
        }

        #[gpui::test]
        fn first_folder_clears_busy_when_status_restates_before_scan_finishes(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let scan_gate = Gate::hold();
            let mut fake = FakeServer::new(false);
            fake.hold_scan = Some(scan_gate.clone());
            fake.emit_servers_on_create = true;

            let (initial_net, events) = fake.connect(ServerRole::Unassigned);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| {
                link.connect(Arc::clone(&initial_net), events, cx);
            });
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            wait_until(cx, "initial empty server reads settled", |cx| {
                fake.unanswered.load(Ordering::SeqCst) == 0
                    && model.read_with(cx, |m, _| {
                        m.sources == Some(Vec::new()) && m.zones == Zones::NoLibrary
                    })
            });

            let add_task = model.update(cx, |model, cx| {
                model.add_folder("/Volumes/Records/Music".to_owned(), cx)
            });
            assert!(model.read_with(cx, |m, _| m.is_busy(Busy::Adding)));

            // Wait until library.create triggered Link::restate (new Arc<Net>, same session)
            // while library.scan is still in flight.
            wait_until(cx, "restated status while library.scan is held", |cx| {
                scan_gate.reached() == 1
                    && link.read_with(cx, |link, _| {
                        link.net().is_some_and(|current| {
                            current.role == ServerRole::Hub
                                && current.holds
                                && !Arc::ptr_eq(&initial_net, &current)
                                && initial_net.same_session(&current)
                        })
                    })
            });

            scan_gate.release();
            let done = Arc::new(AtomicBool::new(false));
            let succeeded = Arc::new(AtomicBool::new(false));
            {
                let done = Arc::clone(&done);
                let succeeded = Arc::clone(&succeeded);
                cx.spawn(async move |_| {
                    let ok = add_task.await;
                    succeeded.store(ok, Ordering::SeqCst);
                    done.store(true, Ordering::SeqCst);
                })
                .detach();
            }
            wait_until(cx, "add_folder completed", |cx| {
                done.load(Ordering::SeqCst)
                    && fake.unanswered.load(Ordering::SeqCst) == 0
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Adding))
            });

            assert!(succeeded.load(Ordering::SeqCst));
            assert!(model.read_with(cx, |m, _| {
                !m.is_busy(Busy::Adding)
                    && m.sources.as_ref().is_some_and(|sources| {
                        sources
                            .iter()
                            .any(|source| source.path.as_deref() == Some("/Volumes/Records/Music"))
                    })
                    && !m.scans.is_empty()
            }));
        }

        #[gpui::test]
        fn stale_operation_clears_only_its_own_busy_slot(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let first_gate = Gate::hold();
            let mut first = FakeServer::new(true);
            first.hold_add = Some(first_gate.clone());
            let (net1, events1) = first.connect(ServerRole::Hub);

            let second_gate = Gate::hold();
            let mut second = FakeServer::new(true);
            second.hold_add = Some(second_gate.clone());
            let (net2, events2) = second.connect(ServerRole::Hub);

            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net1, events1, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            wait_until(cx, "first session settled", |cx| {
                first.unanswered.load(Ordering::SeqCst) == 0
                    && model.read_with(cx, |m, _| m.sources.is_some())
            });

            let op1 = model.update(cx, |model, cx| {
                model.add_folder("/Volumes/One/Music".to_owned(), cx)
            });
            wait_until(cx, "first add_folder reached server", |_| {
                first_gate.reached() == 1
            });
            assert!(model.read_with(cx, |m, _| m.is_busy(Busy::Adding)));

            // Reconnect to a new session and start a new Add Folder while op1 is still in flight.
            link.update(cx, |link, cx| link.connect(net2, events2, cx));
            wait_until(cx, "second session connected", |cx| {
                model.read_with(cx, |m, _| !m.is_busy(Busy::Adding))
            });
            let op2 = model.update(cx, |model, cx| {
                model.add_folder("/Volumes/Two/Music".to_owned(), cx)
            });
            wait_until(cx, "second add_folder reached server", |_| {
                second_gate.reached() == 1
            });
            assert!(model.read_with(cx, |m, _| m.is_busy(Busy::Adding)));

            // Finishing op1 must NOT clear op2's busy slot.
            first_gate.release();
            let op1_done = Arc::new(AtomicBool::new(false));
            {
                let op1_done = Arc::clone(&op1_done);
                cx.spawn(async move |_| {
                    assert!(!op1.await);
                    op1_done.store(true, Ordering::SeqCst);
                })
                .detach();
            }
            wait_until(cx, "op1 finished", |_| op1_done.load(Ordering::SeqCst));
            assert!(model.read_with(cx, |m, _| m.is_busy(Busy::Adding)));

            // Going Away and finishing op2 clears its matching busy slot.
            link.update(cx, |link, cx| {
                link.state = State::Away {
                    why: crate::link::Why::Lost,
                    message: None,
                    data_dir: None,
                };
                cx.emit(LinkEvent::Away);
            });
            second_gate.release();
            let op2_done = Arc::new(AtomicBool::new(false));
            {
                let op2_done = Arc::clone(&op2_done);
                cx.spawn(async move |_| {
                    assert!(!op2.await);
                    op2_done.store(true, Ordering::SeqCst);
                })
                .detach();
            }
            wait_until(cx, "op2 cleared busy on away", |cx| {
                op2_done.load(Ordering::SeqCst)
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Adding))
            });
        }

        #[gpui::test]
        fn refreshing_zones_disables_edits_and_clears_selection_until_loaded(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![
                period("Europe/London", None),
                period("America/New_York", Some("2021-06-01")),
            ];

            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            wait_until(cx, "initial zones loaded", |cx| {
                model.read_with(cx, |m, _| m.zones.is_loaded())
            });

            // Select the second zone, then start a refresh on the same session
            // while another client changed the server's list.
            model.update(cx, |model, _| model.chosen = Some(1));
            let refresh_gate = Gate::hold();
            {
                let mut state = fake.lock();
                state.zones = vec![
                    period("Asia/Tokyo", None),
                    period("Europe/London", Some("2020-01-01")),
                ];
                state.hold_zones = Some(refresh_gate.clone());
            }
            model.update(cx, |model, cx| model.read_zones(cx));

            wait_until(cx, "refresh reached server", |_| {
                refresh_gate.reached() == 1
            });
            // Selection is cleared and writes are blocked while refresh is in flight.
            assert_eq!(model.read_with(cx, |m, _| m.zones.clone()), Zones::Loading);
            assert_eq!(model.read_with(cx, |m, _| m.chosen), None);
            model.update(cx, |model, cx| {
                model.chosen = Some(1);
                model.remove(cx);
                model.adding = Some(Adding {
                    zone: "Europe/Berlin".to_owned(),
                    from: String::new(),
                    refused: false,
                });
                model.add(cx);
            });
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);

            // Releasing the refresh loads the server's new list with no stale selection.
            refresh_gate.release();
            wait_until(cx, "refresh completed", |cx| {
                model.read_with(cx, |m, _| {
                    m.zones.loaded()
                        == Some(
                            &vec![
                                period("Asia/Tokyo", None),
                                period("Europe/London", Some("2020-01-01")),
                            ][..],
                        )
                })
            });
            assert_eq!(model.read_with(cx, |m, _| m.chosen), None);
        }

        #[gpui::test]
        fn a_save_does_not_overwrite_a_newer_zones_read(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];

            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));

            wait_until(cx, "initial zones loaded", |cx| {
                model.read_with(cx, |m, _| m.zones.is_loaded())
            });

            // Hold history.setTimeZones while a newer read_zones starts and fails.
            let save_gate = Gate::hold();
            fake.lock().hold_set_zones = Some(save_gate.clone());
            model.update(cx, |model, cx| {
                model.adding = Some(Adding {
                    zone: "Asia/Tokyo".to_owned(),
                    from: "2026-11-17".to_owned(),
                    refused: false,
                });
                model.add(cx);
            });
            wait_until(cx, "save reached server", |_| save_gate.reached() == 1);

            // A newer refresh starts while the save is still in flight and fails.
            fake.lock().zones_error = Some("Studio Mac does not answer".to_owned());
            model.update(cx, |model, cx| model.read_zones(cx));
            wait_until(cx, "newer refresh failed", |cx| {
                model.read_with(cx, |m, _| {
                    m.zones == Zones::Failed("Studio Mac does not answer".to_owned())
                })
            });

            // Even if the older save's read-back succeeds, it must not overwrite
            // the newer refresh's state.
            fake.lock().zones_error = None;
            save_gate.release();
            wait_until(cx, "save finished", |cx| {
                model.read_with(cx, |m, _| !m.is_busy(Busy::Zones))
            });
            assert_eq!(
                model.read_with(cx, |m, _| m.zones.clone()),
                Zones::Failed("Studio Mac does not answer".to_owned())
            );
        }

        #[gpui::test]
        fn zones_changed_somewhere_else_are_shown_and_never_written_over(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];

            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            wait_until(cx, "initial zones loaded", |cx| {
                model.read_with(cx, |m, _| m.zones.is_loaded())
            });

            // Another client replaces them, and this one adds to what it read.
            {
                let mut state = fake.lock();
                state.zones = vec![period("Europe/Paris", None)];
                state.zones_revision += 1;
            }
            let adding = Adding {
                zone: "Asia/Tokyo".to_owned(),
                from: "2026-11-17".to_owned(),
                refused: false,
            };
            model.update(cx, |model, cx| {
                model.adding = Some(adding.clone());
                model.add(cx);
            });
            wait_until(cx, "refused the stale save", |cx| {
                fake.asked("history.setTimeZones") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Zones))
            });
            cx.run_until_parked();
            // Nothing was written: the list is the other client's, what
            // happened is said, and the form is as it was.
            assert_eq!(fake.lock().sent_zones, Vec::<Vec<TimeZonePeriod>>::new());
            model.read_with(cx, |m, _| {
                assert_eq!(m.zones.loaded(), Some(&[period("Europe/Paris", None)][..]));
                assert_eq!(
                    m.problems.get(&Group::Zones).map(String::as_str),
                    Some(ZONES_CHANGED)
                );
                assert_eq!(m.adding.as_ref(), Some(&adding));
            });

            // Tried again, it is added to the list as it is now.
            model.update(cx, |model, cx| model.add(cx));
            wait_until(cx, "saved the zone", |cx| {
                model.read_with(cx, |m, _| !m.is_busy(Busy::Zones) && m.adding.is_none())
            });
            assert_eq!(
                fake.lock().sent_zones,
                vec![vec![
                    period("Europe/Paris", None),
                    period("Asia/Tokyo", Some("2026-11-17")),
                ]]
            );
            assert!(model.read_with(cx, |m, _| !m.problems.contains_key(&Group::Zones)));
        }

        /// The Settings window on its Last.fm section, on `fake`'s zones.
        fn lastfm_window<'a>(
            fake: &FakeServer,
            cx: &'a mut gpui::TestAppContext,
        ) -> (
            Entity<crate::settings::Settings>,
            Entity<Model>,
            &'a mut gpui::VisualTestContext,
        ) {
            cx.executor().allow_parking();
            cx.update(crate::input::bind_keys);
            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            wait_until(cx, "loaded zones", |cx| {
                model.read_with(cx, |m, _| m.zones.is_loaded() && m.lastfm.is_some())
            });
            let shown = model.clone();
            let (settings, cx) = cx.add_window_view(|window, cx| {
                crate::settings::Settings::new(shown, Section::Lastfm, false, window, cx)
            });
            cx.simulate_window_resize(cx.window_handle(), gpui::size(px(640.), px(1600.)));
            assert!(cx.refresh().is_ok());
            (settings, model, cx)
        }

        #[gpui::test]
        fn about_links_artist_picture_sources(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (_, _, cx) = lastfm_window(&fake, cx);
            let tab = cx
                .debug_bounds("settings-tab-about")
                .unwrap_or_else(|| unreachable!());
            cx.simulate_click(tab.center(), gpui::Modifiers::none());
            assert!(cx.refresh().is_ok());
            let notice = crate::words::credits::ABOUT_DISCOGS;
            assert!(cx.debug_bounds(notice).is_some());
            for (name, url) in [
                ("Fanart.tv", "https://fanart.tv"),
                ("TheAudioDB", "https://www.theaudiodb.com"),
            ] {
                let button = cx
                    .debug_bounds(name)
                    .unwrap_or_else(|| unreachable!("missing {name}"));
                cx.simulate_click(button.center(), gpui::Modifiers::none());
                assert_eq!(cx.opened_url().as_deref(), Some(url));
            }
            let activate = |cx: &mut gpui::VisualTestContext| {
                cx.simulate_keystrokes("space");
                cx.simulate_event(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse("space").unwrap_or_else(|_| unreachable!()),
                });
            };
            cx.simulate_keystrokes("shift-tab shift-tab");
            activate(cx);
            assert_eq!(cx.opened_url().as_deref(), Some("https://fanart.tv"));
            cx.simulate_keystrokes("tab");
            activate(cx);
            assert_eq!(
                cx.opened_url().as_deref(),
                Some("https://www.theaudiodb.com")
            );
        }

        /// The Settings window on its Last.fm section, on `fake`'s zones,
        /// with the form for a zone open and its date field clicked into.
        fn date_clicked_into<'a>(
            fake: &FakeServer,
            cx: &'a mut gpui::TestAppContext,
        ) -> (
            Entity<crate::settings::Settings>,
            Entity<Model>,
            &'a mut gpui::VisualTestContext,
        ) {
            let (settings, model, cx) = lastfm_window(fake, cx);
            model.update(cx, |model, cx| model.start_adding(&test_clock(), cx));
            assert!(cx.refresh().is_ok());
            let Some(field) = cx.debug_bounds("zone-date") else {
                unreachable!("the form's date field is drawn");
            };
            cx.simulate_click(field.center(), gpui::Modifiers::none());
            assert!(date_focused(&model, cx));
            (settings, model, cx)
        }

        fn date_focused(model: &Entity<Model>, cx: &mut gpui::VisualTestContext) -> bool {
            cx.update(|window, cx| model.read(cx).date.read(cx).focused(window))
        }

        /// Types `text` over what the focused field holds.
        fn retype(text: &str, cx: &mut gpui::VisualTestContext) {
            cx.simulate_keystrokes("secondary-a");
            cx.simulate_input(text);
            assert!(cx.refresh().is_ok());
        }

        #[gpui::test]
        fn date_field_sends_the_date_typed(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (_, model, cx) = date_clicked_into(&fake, cx);
            let today = words::today(&test_clock());
            assert_eq!(
                model.read_with(cx, |m, cx| m.date.read(cx).text().to_string()),
                today
            );

            retype("2024-03-14", cx);
            assert_ne!(today, "2024-03-14");
            let zone = model.read_with(cx, |m, _| {
                assert_eq!(
                    m.adding.as_ref().map(|a| a.from.as_str()),
                    Some("2024-03-14")
                );
                m.adding
                    .as_ref()
                    .map(|a| a.zone.clone())
                    .unwrap_or_default()
            });
            cx.simulate_keystrokes("enter");
            wait_until(cx, "saved the zone", |cx| {
                fake.asked("history.setTimeZones") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Zones) && m.adding.is_none())
            });
            assert_eq!(
                fake.lock().sent_zones,
                vec![vec![
                    period("Europe/London", None),
                    period(&zone, Some("2024-03-14")),
                ]]
            );
        }

        #[gpui::test]
        fn date_field_refuses_a_malformed_date_before_asking(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (_, model, cx) = date_clicked_into(&fake, cx);

            retype("14/03/2024", cx);
            // As the form's Add does.
            model.update(cx, |model, cx| model.add(cx));
            cx.run_until_parked();
            assert!(cx.refresh().is_ok());
            assert_eq!(fake.asked("history.setTimeZones"), 0);
            assert!(model.read_with(cx, |m, _| m.adding.as_ref().is_some_and(|a| a.refused)));
            assert!(cx.debug_bounds("zone-date-problem").is_some());

            // Return asks no more, and the words go once the date is changed.
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);
            retype("2024-03-14", cx);
            assert!(model.read_with(cx, |m, _| m.adding.as_ref().is_some_and(|a| !a.refused)));
            assert!(cx.debug_bounds("zone-date-problem").is_none());
        }

        #[gpui::test]
        fn date_field_gives_the_keys_back_on_a_press_outside(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            let (_, model, cx) = date_clicked_into(&fake, cx);
            let Some(field) = cx.debug_bounds("zone-date") else {
                unreachable!("the form's date field is drawn");
            };
            // On the window's margin, beside the form.
            cx.simulate_click(
                gpui::point(px(4.), field.center().y),
                gpui::Modifiers::none(),
            );
            assert!(!date_focused(&model, cx));
            // Its edge, inside the border but not on the text, takes the keys.
            cx.simulate_click(
                gpui::point(field.left() + px(3.), field.center().y),
                gpui::Modifiers::none(),
            );
            assert!(date_focused(&model, cx));
        }

        #[gpui::test]
        fn date_field_keeps_modified_deletes_from_the_zone_chosen(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![
                period("Europe/London", None),
                period("Asia/Tokyo", Some("2020-01-01")),
            ];
            let (settings, model, cx) = date_clicked_into(&fake, cx);
            model.update(cx, |model, _| model.chosen = Some(0));
            for keys in ["shift-backspace", "alt-delete", "shift-delete"] {
                cx.simulate_keystrokes(keys);
                // A removal is under way from the moment it is asked for.
                assert!(
                    model.read_with(cx, |m, _| !m.is_busy(Busy::Zones)),
                    "{keys}"
                );
            }
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);
            assert_eq!(model.read_with(cx, |m, _| m.chosen), Some(0));

            // Once the form is closed, the list's own Backspace removes it.
            cx.simulate_keystrokes("escape");
            assert!(model.read_with(cx, |m, _| m.adding.is_none()));
            cx.update(|window, cx| {
                let list = settings.read(cx).zones_focus.clone();
                window.focus(&list, cx);
            });
            cx.simulate_keystrokes("backspace");
            wait_until(cx, "removed the zone", |cx| {
                fake.asked("history.setTimeZones") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Zones))
            });
            assert_eq!(
                fake.lock().sent_zones,
                vec![vec![period("Asia/Tokyo", Some("2020-01-01"))]]
            );
        }

        #[gpui::test]
        fn add_button_click_focuses_the_date(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (_, model, cx) = lastfm_window(&fake, cx);
            let Some(add) = cx.debug_bounds("add-a-zone") else {
                unreachable!("the list's + is drawn");
            };
            cx.simulate_click(add.center(), gpui::Modifiers::none());
            assert!(model.read_with(cx, |m, _| m.adding.is_some()));
            assert!(date_focused(&model, cx));
            // Typing replaces the date the form opened with.
            cx.simulate_input("2024-03-14");
            assert_eq!(
                model.read_with(cx, |m, _| m.adding.clone().map(|a| a.from)),
                Some("2024-03-14".to_owned())
            );
        }

        #[gpui::test]
        fn add_button_key_focuses_the_date(cx: &mut gpui::TestAppContext) {
            // No zones: the list's only stop is its +.
            let fake = FakeServer::new(true);
            let (settings, model, cx) = lastfm_window(&fake, cx);
            let list = settings.read_with(cx, |s, _| s.zones_focus.clone());
            let on_add = |cx: &mut gpui::VisualTestContext| {
                cx.update(|window, cx| {
                    list.contains_focused(window, cx) && !list.is_focused(window)
                })
            };
            for _ in 0..40 {
                if on_add(cx) {
                    break;
                }
                cx.simulate_keystrokes("tab");
            }
            assert!(on_add(cx), "Tab never reached the list's +");
            // A focused button clicks on the key's release.
            assert!(cx.refresh().is_ok());
            cx.update(|window, cx| {
                use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};
                let keystroke = Keystroke::parse("space").unwrap_or_default();
                let down = KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                };
                let _ = window.dispatch_event(PlatformInput::KeyDown(down), cx);
                let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
            });
            // The form drawn, its + disabled: the date still has the keys.
            assert!(cx.refresh().is_ok());
            assert!(model.read_with(cx, |m, _| m.adding.is_some()));
            assert!(date_focused(&model, cx));
            cx.simulate_input("2024-03-14");
            assert_eq!(
                model.read_with(cx, |m, _| m.adding.clone().map(|a| a.from)),
                Some("2024-03-14".to_owned())
            );
        }

        #[gpui::test]
        fn add_button_lets_go_of_the_zone_chosen(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (_, model, cx) = lastfm_window(&fake, cx);
            model.update(cx, |model, _| model.chosen = Some(0));
            let Some(add) = cx.debug_bounds("add-a-zone") else {
                unreachable!("the list's + is drawn");
            };
            cx.simulate_click(add.center(), gpui::Modifiers::none());
            assert!(model.read_with(cx, |m, _| m.adding.is_some()));
            assert_eq!(model.read_with(cx, |m, _| m.chosen), None);
        }

        #[gpui::test]
        fn zone_list_backspace_ignored_while_adding(cx: &mut gpui::TestAppContext) {
            let fake = FakeServer::new(true);
            fake.lock().zones = vec![
                period("Europe/London", None),
                period("Asia/Tokyo", Some("2020-01-01")),
            ];
            let (settings, model, cx) = date_clicked_into(&fake, cx);
            // A zone chosen in the list, with the form still open below it.
            model.update(cx, |model, _| model.chosen = Some(0));
            cx.update(|window, cx| {
                let list = settings.read(cx).zones_focus.clone();
                window.focus(&list, cx);
            });
            for keys in ["backspace", "delete"] {
                cx.simulate_keystrokes(keys);
                assert!(
                    model.read_with(cx, |m, _| !m.is_busy(Busy::Zones)),
                    "{keys}"
                );
            }
            cx.run_until_parked();
            assert_eq!(fake.asked("history.setTimeZones"), 0);
            assert!(model.read_with(cx, |m, _| m.adding.is_some()));
        }

        #[gpui::test]
        fn a_status_read_that_answers_late_cannot_undo_a_newer_switch(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().watching = Some(false);
            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            let watching = |cx: &mut gpui::TestAppContext| {
                model.read_with(cx, |model, _| {
                    Some(model.status.as_ref()?.watch.as_ref()?.on)
                })
            };
            wait_until(cx, "read the status", |cx| watching(cx) == Some(false));

            // A read asked before the switch is turned answers after it.
            let gate = Gate::hold();
            fake.lock().hold_status = Some(gate.clone());
            model.update(cx, |model, cx| model.read_status(cx));
            wait_until(cx, "asked for the status", |_| gate.reached() == 1);
            model.update(cx, |model, cx| model.set_watching(true, cx));
            wait_until(cx, "turned watching on", |cx| {
                watching(cx) == Some(true)
                    && model.read_with(cx, |model, _| !model.is_busy(Busy::Watching))
            });
            gate.release();
            wait_until(cx, "had every call answered", |_| {
                fake.unanswered.load(Ordering::SeqCst) == 0
            });
            assert_eq!(watching(cx), Some(true), "the late read is dropped");
        }

        #[gpui::test]
        fn what_was_read_in_one_session_does_not_stand_in_the_next(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            let read = |cx: &mut gpui::TestAppContext| {
                model.read_with(cx, |model, _| {
                    [
                        model.sources.is_some(),
                        model.pictures.is_some(),
                        model.lastfm.is_some(),
                        model.status.is_some(),
                    ]
                })
            };
            wait_until(cx, "read everything", |cx| read(cx) == [true; 4]);
            link.update(cx, |_, cx| cx.emit(LinkEvent::Away));
            assert_eq!(read(cx), [false; 4], "nothing is known while away");

            wait_until(cx, "had every call answered", |_| {
                fake.unanswered.load(Ordering::SeqCst) == 0
            });
            let (net, events) = fake.connect(ServerRole::Hub);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            wait_until(cx, "read everything again", |cx| read(cx) == [true; 4]);
            // The next session's status never answers: the last one's is not shown.
            let never = Gate::hold();
            fake.lock().hold_status = Some(never.clone());
            let (net, events) = fake.connect(ServerRole::Hub);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            wait_until(cx, "read all but the held status", |cx| {
                never.reached() > 0 && read(cx) == [true, true, true, false]
            });
            never.release();
            wait_until(
                cx,
                "read the new session's status and answered all calls",
                |cx| read(cx) == [true; 4] && fake.unanswered.load(Ordering::SeqCst) == 0,
            );
        }

        #[gpui::test]
        fn what_went_wrong_in_one_session_is_not_said_in_the_next(cx: &mut gpui::TestAppContext) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            let (net, events) = fake.connect(ServerRole::Hub);
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            model.update(cx, |model, _| {
                model
                    .problems
                    .insert(Group::Pictures, "The folder could not be read.".to_owned());
                model.signing_in = SigningIn::Waiting {
                    approval_url: SecretUrl::new("https://last.fm/api/auth/?token=1".to_owned()),
                };
            });
            // Restating on the same hub keeps an existing Pictures import/chooser error.
            let (restated_net, _) = fake.connect(ServerRole::Hub);
            link.update(cx, |_, cx| cx.emit(LinkEvent::Restated(restated_net)));
            wait_until(cx, "restated pictures read", |_| {
                fake.unanswered.load(Ordering::SeqCst) == 0
            });
            model.read_with(cx, |model, _| {
                assert!(model.problems.contains_key(&Group::Pictures));
            });

            // Reconnecting to a new session clears both prior errors and stale sign-in state.
            let (net, events) = fake.connect(ServerRole::Hub);
            link.update(cx, |link, cx| link.connect(net, events, cx));
            model.read_with(cx, |model, _| {
                assert!(!model.problems.contains_key(&Group::Pictures));
                assert_eq!(model.signing_in, SigningIn::Idle);
            });
        }

        #[gpui::test]
        fn satellite_skips_picture_folders_and_blocks_hub_only_writes(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().watching = Some(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (base_net, events) = fake.connect(ServerRole::Satellite);
            let sat_net = Arc::new(Net::satellite(Arc::clone(&base_net.client), true));
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| link.connect(sat_net, events, cx));
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            wait_until(cx, "satellite initial reads settled", |cx| {
                model.read_with(cx, |m, _| {
                    m.sources.is_some()
                        && m.lastfm.is_some()
                        && m.status.is_some()
                        && m.zones.is_loaded()
                }) && fake.unanswered.load(Ordering::SeqCst) == 0
            });

            // Must never call images.folders on a satellite or show a red Pictures error.
            assert_eq!(fake.asked("images.folders"), 0);
            model.read_with(cx, |m, _| {
                assert!(m.pictures.is_none());
                assert!(!m.problems.contains_key(&Group::Pictures));
            });

            // Hub-only mutations are blocked before sending any RPC.
            let added = model.update(cx, |m, cx| {
                m.set_watching(false, cx);
                m.import_pictures(Some("/tmp/artists".to_owned()), cx);
                m.sign_in(cx);
                m.sign_out(cx);
                m.set_scrobbling(true, cx);
                m.add_folder("/tmp/music".to_owned(), cx)
            });
            cx.run_until_parked();
            assert!(!futures::executor::block_on(added));
            for blocked in [
                "images.folders",
                "images.import",
                "sources.add",
                "sources.setWatching",
                "lastfm.signInStart",
                "lastfm.signOut",
                "lastfm.setScrobbling",
            ] {
                assert_eq!(fake.asked(blocked), 0, "{blocked} must not be called");
            }
            model.read_with(cx, |m, _| assert!(m.problems.is_empty()));

            // Forwarded library:write calls still work on a writable satellite.
            model.update(cx, |m, cx| m.sync_now(cx));
            wait_until(cx, "forwarded lastfm.sync ran", |cx| {
                fake.asked("lastfm.sync") == 1
                    && model.read_with(cx, |m, _| !m.is_busy(Busy::Syncing))
            });

            // Rendering Library on a satellite shows read-only watch row without errors.
            let (_settings, cx) = cx.add_window_view(|window, cx| {
                crate::settings::Settings::new(model.clone(), Section::Library, true, window, cx)
            });
            cx.simulate_window_resize(
                cx.window_handle(),
                gpui::size(
                    px(crate::settings::WIDTH),
                    px(crate::settings::FIRST_HEIGHT),
                ),
            );
            assert!(cx.refresh().is_ok());
            assert!(cx.debug_bounds("watch-hub-only").is_some());
        }

        #[gpui::test]
        fn read_only_session_blocks_library_write_folder_and_lastfm_controls(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            let fake = FakeServer::new(true);
            fake.lock().watching = Some(true);
            fake.lock().zones = vec![period("Europe/London", None)];
            let (base_net, events) = fake.connect(ServerRole::Hub);
            let mut restricted = Net::test_session(Arc::clone(&base_net.client), ServerRole::Hub);
            restricted.changes_library = false;
            restricted.manages_folders = false;
            restricted.manages_server = false;
            restricted.connects_services = false;
            let link = cx.update(crate::link::unlinked);
            link.update(cx, |link, cx| {
                link.connect(Arc::new(restricted), events, cx)
            });
            let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
            wait_until(cx, "restricted initial reads settled", |cx| {
                model.read_with(cx, |m, _| {
                    m.sources.is_some()
                        && m.lastfm.is_some()
                        && m.status.is_some()
                        && m.zones.is_loaded()
                }) && fake.unanswered.load(Ordering::SeqCst) == 0
            });

            assert_eq!(fake.asked("images.folders"), 0);
            model.read_with(cx, |m, _| {
                assert!(!m.problems.contains_key(&Group::Pictures))
            });

            let clock = test_clock();
            let added = model.update(cx, |m, cx| {
                m.chosen = Some(0);
                m.scan_all(cx);
                m.stop_scans(cx);
                m.set_watching(false, cx);
                m.dismiss_record(cx);
                m.import_pictures(Some("/tmp/artists".to_owned()), cx);
                m.sign_in(cx);
                m.sign_out(cx);
                m.set_scrobbling(true, cx);
                m.sync_now(cx);
                m.start_adding(&clock, cx);
                m.remove(cx);
                m.add_folder("/tmp/music".to_owned(), cx)
            });
            cx.run_until_parked();
            assert!(!futures::executor::block_on(added));
            model.read_with(cx, |m, _| assert!(m.adding.is_none()));
            for blocked in [
                "images.folders",
                "images.import",
                "sources.add",
                "sources.setWatching",
                "library.scan",
                "jobs.cancel",
                "health.dismiss",
                "lastfm.signInStart",
                "lastfm.signOut",
                "lastfm.setScrobbling",
                "lastfm.sync",
                "history.setTimeZones",
            ] {
                assert_eq!(fake.asked(blocked), 0, "{blocked} must not be called");
            }
        }

        #[gpui::test]
        fn satellite_unconfigured_lastfm_omits_local_data_folder_row(
            cx: &mut gpui::TestAppContext,
        ) {
            cx.executor().allow_parking();
            for is_satellite in [true, false] {
                let fake = FakeServer::new(true);
                fake.lock().lastfm_configured = Some(false);
                let (base_net, events) = fake.connect(if is_satellite {
                    ServerRole::Satellite
                } else {
                    ServerRole::Hub
                });
                let net = if is_satellite {
                    Arc::new(Net::satellite(Arc::clone(&base_net.client), true))
                } else {
                    base_net
                };
                let link = cx.update(crate::link::unlinked);
                link.update(cx, |link, cx| link.connect(net, events, cx));
                let model = cx.update(|cx| super::super::new(link.clone(), true, cx));
                model.update(cx, |m, _| {
                    m.data_dir = Some(PathBuf::from("/local/satellite/data"));
                });
                wait_until(cx, "unconfigured lastfm read", |cx| {
                    model.read_with(cx, |m, _| m.lastfm.as_ref().is_some_and(|l| !l.configured))
                });
                let (_settings, cx) = cx.add_window_view(|window, cx| {
                    crate::settings::Settings::new(model.clone(), Section::Lastfm, true, window, cx)
                });
                cx.simulate_window_resize(
                    cx.window_handle(),
                    gpui::size(
                        px(crate::settings::WIDTH),
                        px(crate::settings::FIRST_HEIGHT),
                    ),
                );
                assert!(cx.refresh().is_ok());
                assert_eq!(
                    cx.debug_bounds("lastfm-local-dir").is_some(),
                    !is_satellite,
                    "local data_dir row must only render on non-satellite servers"
                );
            }
        }
    }
}
