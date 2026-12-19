//! The masters a satellite is pulling from its hub, each written to a partial
//! file of the cache that its player reads as it comes, and kept once it is
//! whole. See "Progressive masters" in docs/internals/playback.md.

use std::fs::File;
use std::io::SeekFrom;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ritornel_contract::{HubCopy, Id, route};
use ritornel_playback::Arriving;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tracing::{info, warn};

use crate::dispatch::lock;
use crate::hub_catalog::{HubCache, digest_of, discard, facts_of, file_name};
use crate::playback::Wake;
use crate::uplink::Uplink;

/// How much sound a decoder that ran out waits to have again before it goes
/// on.
const LEAD_MS: u64 = 2_000;

/// What stands for [`LEAD_MS`] of a master whose length in time is not known,
/// and the least it is of any.
const LEAST_LEAD: u64 = 256 * 1024;

/// How long a master that had begun to come may bring nothing more, its
/// requests failing, before the hub counts as away. What has come plays on
/// meanwhile.
const LOST_AFTER: Duration = Duration::from_secs(10);

/// How long after a request fails the next is made.
const RETRY_AFTER: Duration = Duration::from_millis(500);

/// How long a stop waits for what is being pulled to be let go of.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// How often a wait for another master to come looks whether it is still
/// wanted.
const LOOK: Duration = Duration::from_millis(100);

/// How long `write_range` waits to finish draining a small remainder (at most
/// one search block) or clean EOF while another reader waits elsewhere before
/// abandoning a stalled connection.
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Why no more of a master is coming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CutOff {
    /// The hub does not answer. What has come stays, and more is asked for
    /// when it is wanted again.
    Unreachable(String),
    /// The hub says it has no such master, or it cannot be kept here.
    Gone(String),
}

impl CutOff {
    fn why(&self) -> &str {
        match self {
            Self::Unreachable(why) | Self::Gone(why) => why,
        }
    }
}

/// How pulling a master stands.
#[derive(Debug)]
enum Stage {
    Coming,
    /// Rejected by the decoder; `fetching` tells whether its pull still runs.
    Unplayable {
        fetching: bool,
    },
    /// No more of it has come since then.
    CutOff(CutOff, Instant),
}

/// One master being pulled.
#[derive(Debug)]
pub(crate) struct Master {
    copy: HubCopy,
    /// Where it is kept once it is whole, and where it is written until then.
    kept: PathBuf,
    part: PathBuf,
    arriving: Arc<Arriving>,
    through: Arc<Uplink>,
    /// The track it is asked of the hub for, and every one it is pulled for.
    appearance: Id,
    appearances: Mutex<Vec<Id>>,
    stage: Mutex<Stage>,
    cancel: tokio::sync::watch::Sender<bool>,
}

impl Master {
    pub(crate) fn copy(&self) -> &HubCopy {
        &self.copy
    }

    pub(crate) fn kept(&self) -> &Path {
        &self.kept
    }

    pub(crate) fn arriving(&self) -> &Arc<Arriving> {
        &self.arriving
    }

    /// Why no more of it is coming, if none is.
    pub(crate) fn cut_off(&self) -> Option<CutOff> {
        match &*lock(&self.stage) {
            Stage::Coming | Stage::Unplayable { .. } => None,
            Stage::CutOff(why, _) => Some(why.clone()),
        }
    }

    /// No more of it is coming. Whoever its readers tell finds why here.
    fn stopped(&self, cut: CutOff) {
        let mut stage = lock(&self.stage);
        self.arriving.cut_off(cut.why().to_owned());
        match &mut *stage {
            Stage::Unplayable { fetching } => *fetching = false,
            stage => *stage = Stage::CutOff(cut, Instant::now()),
        }
    }

    /// Goes on with it, if no more of it was coming and it has not been
    /// rejected. Whether it is to be begun.
    fn goes_on(&self) -> bool {
        let mut stage = lock(&self.stage);
        let cut = !self.is_rejected() && matches!(*stage, Stage::CutOff(..));
        if cut {
            *stage = Stage::Coming;
            self.arriving.resumed();
        }
        cut
    }

    /// Whether the hub may be asked for the rest of it again, some time after
    /// it was lost.
    fn may_go_on(&self) -> bool {
        let lost = matches!(
            &*lock(&self.stage),
            Stage::CutOff(CutOff::Unreachable(_), since) if since.elapsed() >= LOST_AFTER
        );
        lost && self.is_read() && self.through.route().is_some() && !self.through.ended()
    }

    /// It is not to be kept, nor to come any further. Whether it still comes,
    /// and so lets go of what it wrote itself.
    fn reject(&self) -> bool {
        // Held as one that has come whole takes its kept name, so that of the
        // two, one sees the other's.
        let stage = lock(&self.stage);
        self.cancel.send_replace(true);
        matches!(*stage, Stage::Coming | Stage::Unplayable { fetching: true })
    }

    fn is_rejected(&self) -> bool {
        *self.cancel.borrow()
    }

    fn is_fetching(&self) -> bool {
        let stage = lock(&self.stage);
        matches!(*stage, Stage::Coming | Stage::Unplayable { fetching: true })
    }

    /// Marks this master as rejected by the decoder so it is never kept, and
    /// discards its kept file if promotion already finished.
    pub(crate) fn mark_unplayable(&self) {
        let mut stage = lock(&self.stage);
        let fetching = matches!(*stage, Stage::Coming | Stage::Unplayable { fetching: true });
        *stage = Stage::Unplayable { fetching };
        if self.arriving.facts().is_some() && self.arriving.facts() == facts_of(&self.kept) {
            discard(&self.kept);
        }
    }

    /// Whether all its bytes have come while still arriving and playable, so
    /// only keeping it remains.
    fn may_finish(&self) -> bool {
        matches!(*lock(&self.stage), Stage::Coming) && self.arriving.is_whole()
    }

    /// Gives it its kept name, unless it has been rejected or marked
    /// unplayable. Whether it did.
    fn promote(&self) -> std::io::Result<bool> {
        let stage = lock(&self.stage);
        if self.is_rejected() || !matches!(*stage, Stage::Coming) {
            return Ok(false);
        }
        std::fs::rename(&self.part, &self.kept)?;
        if let Some(facts) = facts_of(&self.kept) {
            self.arriving.finished(facts);
        }
        Ok(true)
    }

    /// Whether anything but this reads it: the player, or the copy it is to
    /// be handed.
    fn is_read(&self) -> bool {
        Arc::strong_count(&self.arriving) > 1
    }
}

/// The masters being pulled.
#[derive(Debug, Default)]
pub(crate) struct Masters {
    pulling: Mutex<Vec<Arc<Master>>>,
    /// Those that came whole since they were last asked for.
    whole: Mutex<Vec<PathBuf>>,
    changed: Condvar,
    /// The thread that pulls masters, which hears when one has come.
    wake: Arc<Wake>,
}

impl Masters {
    pub(crate) fn new(wake: Arc<Wake>) -> Self {
        Self {
            wake,
            ..Self::default()
        }
    }

    /// The master for `copy`, to be kept at `kept`: the one that is on its
    /// way, or one that begins to come now.
    pub(crate) fn pull(
        self: &Arc<Self>,
        appearance: Id,
        copy: &HubCopy,
        kept: &Path,
        through: &Arc<Uplink>,
        index: &Arc<HubCache>,
    ) -> std::io::Result<Arc<Master>> {
        let mut pulling = lock(&self.pulling);
        if let Some(held) = pulling
            .iter()
            .find(|held| {
                !held.is_rejected() && held.kept == kept && Arc::ptr_eq(&held.through, through)
            })
            .cloned()
        {
            let mut appearances = lock(&held.appearances);
            if !appearances.contains(&appearance) {
                appearances.push(appearance);
            }
            drop(appearances);
            if held.goes_on() {
                self.begin(&held, index);
            }
            return Ok(held);
        }
        index.record_cache_miss();
        let (part, file) = partial(kept)?;
        let arriving =
            Arriving::new(file, copy.size_bytes, lead(copy)).inspect_err(|_| discard(&part))?;
        let master = Arc::new(Master {
            copy: copy.clone(),
            kept: kept.to_owned(),
            part,
            arriving: Arc::new(arriving),
            through: Arc::clone(through),
            appearance,
            appearances: Mutex::new(vec![appearance]),
            stage: Mutex::new(Stage::Coming),
            cancel: tokio::sync::watch::Sender::new(false),
        });
        pulling.push(Arc::clone(&master));
        drop(pulling);
        self.begin(&master, index);
        Ok(master)
    }

    /// Goes on with the masters that were cut off and are still read, now that
    /// the hub may answer: what plays of one then has the rest before it runs
    /// out.
    pub(crate) fn go_on(self: &Arc<Self>, index: &Arc<HubCache>) {
        let held = lock(&self.pulling).clone();
        for held in held {
            if held.may_go_on() && held.goes_on() {
                self.begin(&held, index);
            }
        }
    }

    /// The master on its way for `appearance` through the link `through`, if
    /// there is one: what came through another is of a library this server may
    /// have left.
    pub(crate) fn of(&self, appearance: Id, through: &Arc<Uplink>) -> Option<Arc<Master>> {
        lock(&self.pulling)
            .iter()
            .find(|held| {
                Arc::ptr_eq(&held.through, through)
                    && !held.is_rejected()
                    && lock(&held.appearances).contains(&appearance)
            })
            .cloned()
    }

    /// Lets go of every master on its way that nothing reads and that may not
    /// still finish, but the one to be kept at `kept`: what the player waits
    /// for has the link to itself.
    pub(crate) fn let_go_unread(&self, kept: &Path) {
        self.let_go(|held| held.kept != kept && !held.is_read() && !held.may_finish());
    }

    /// Lets go of every master on its way that nothing reads, may not still
    /// finish, and is for none of the tracks `awaited`: the player has left
    /// them.
    pub(crate) fn let_go_left(&self, awaited: &[Id]) {
        self.let_go(|held| {
            !held.is_read()
                && !held.may_finish()
                && !lock(&held.appearances)
                    .iter()
                    .any(|id| awaited.contains(id))
        });
    }

    /// Lets go of every master on its way through a link that is over.
    pub(crate) fn let_go_unlinked(&self) {
        self.let_go(|held| held.through.ended());
    }

    /// Lets go of the master `arriving` reads from, which the player could not
    /// play: if it has come whole, its kept file goes.
    pub(crate) fn let_go_of(&self, arriving: &Arc<Arriving>, kept: &Path) {
        // Either this is first, and it is never kept, or it has been and says
        // what it is.
        self.let_go(|held| Arc::ptr_eq(&held.arriving, arriving));
        if arriving.facts().is_some() && arriving.facts() == facts_of(kept) {
            discard(kept);
        }
    }

    fn let_go(&self, which: impl Fn(&Master) -> bool) {
        lock(&self.pulling).retain(|held| {
            if !which(held) {
                return true;
            }
            // One that comes lets go of itself.
            let coming = held.reject();
            if !coming {
                discard(&held.part);
            }
            coming
        });
    }

    /// Waits until no master but the one to be kept at `kept` is coming, so
    /// that the next track's slows none that plays. Whether it was `wanted`
    /// to the end.
    pub(crate) fn wait_for_others(&self, kept: &Path, wanted: &dyn Fn() -> bool) -> bool {
        let mut pulling = lock(&self.pulling);
        while pulling
            .iter()
            .any(|held| held.kept != kept && held.is_fetching())
        {
            (pulling, _) = self
                .changed
                .wait_timeout(pulling, LOOK)
                .unwrap_or_else(PoisonError::into_inner);
            // Not with it held: what is wanted is the player's to say.
            drop(pulling);
            if !wanted() {
                return false;
            }
            pulling = lock(&self.pulling);
        }
        true
    }

    /// The kept paths of masters still in flight, including those promoted
    /// before they enter `whole` and leave `pulling`.
    pub(crate) fn pulling_kept(&self) -> Vec<PathBuf> {
        lock(&self.pulling)
            .iter()
            .filter(|held| !held.is_rejected())
            .map(|held| held.kept.clone())
            .collect()
    }

    /// The masters that came whole since this was last asked.
    pub(crate) fn take_whole(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *lock(&self.whole))
    }

    /// Lets go of every master on its way and waits until each has removed
    /// what it wrote: the server is stopping.
    pub(crate) fn stop(&self) {
        self.let_go(|_| true);
        let deadline = Instant::now() + STOP_WAIT;
        let mut pulling = lock(&self.pulling);
        while !pulling.is_empty() && Instant::now() < deadline {
            (pulling, _) = self
                .changed
                .wait_timeout(pulling, LOOK)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Begins to pull a master, or goes on with one that was cut off.
    fn begin(self: &Arc<Self>, master: &Arc<Master>, index: &Arc<HubCache>) {
        let (masters, master, index) = (Arc::clone(self), Arc::clone(master), Arc::clone(index));
        let through = Arc::clone(&master.through);
        through.spawn(async move {
            let started = Instant::now();
            let mut cancelled = master.cancel.subscribe();
            let fetched = tokio::select! {
                biased;
                () = master.through.stop_passed() => None,
                _ = cancelled.wait_for(|cancelled| *cancelled) => None,
                fetched = fetch(&master) => Some(fetched),
            };
            match fetched {
                Some(Ok(())) => {
                    let finishing = Arc::clone(&master);
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let finished =
                        tokio::task::spawn_blocking(move || keep(&finishing, &index, ms)).await;
                    if let Ok(true) = finished {
                        lock(&masters.whole).push(master.kept.clone());
                    } else {
                        discard_async(master.part.clone()).await;
                    }
                    masters.ended(&master);
                }
                Some(Err(cut)) => {
                    warn!(
                        source_item = %master.copy.source_item_id,
                        why = cut.why(),
                        "a master could not be pulled from the hub"
                    );
                    // With nothing of it here, there is nothing to go on from.
                    let gone = matches!(cut, CutOff::Gone(_)) || master.arriving.is_empty();
                    if gone || master.through.ended() {
                        // Mark rejected before waking readers so a concurrent
                        // `pull()` cannot revive this master while
                        // `discard_async` is removing its partial file.
                        master.reject();
                    }
                    master.stopped(cut);
                    // After that, as whoever ends the link or lets go of it looks
                    // for one that was cut off.
                    if master.is_rejected() || master.through.ended() {
                        discard_async(master.part.clone()).await;
                        masters.ended(&master);
                    } else {
                        masters.notify();
                    }
                }
                None => {
                    let why = "it is no longer being pulled".to_owned();
                    master.stopped(CutOff::Unreachable(why));
                    discard_async(master.part.clone()).await;
                    masters.ended(&master);
                }
            }
        });
    }

    fn ended(&self, master: &Arc<Master>) {
        lock(&self.pulling).retain(|held| !Arc::ptr_eq(held, master));
        self.notify();
    }

    fn notify(&self) {
        self.changed.notify_all();
        self.wake.wake();
    }
}

/// How many bytes of a master are [`LEAD_MS`] of its sound.
fn lead(copy: &HubCopy) -> u64 {
    let duration_ms = u64::try_from(copy.duration_ms).unwrap_or(0);
    copy.size_bytes
        .saturating_mul(LEAD_MS)
        .checked_div(duration_ms)
        .unwrap_or(0)
        .max(LEAST_LEAD)
}

/// A partial file for the master to be kept at `kept`, which no other pull of
/// it writes.
fn partial(kept: &Path) -> std::io::Result<(PathBuf, File)> {
    static PULLS: AtomicU64 = AtomicU64::new(0);
    if let Some(cache) = kept.parent() {
        std::fs::create_dir_all(cache)?;
    }
    let pull = PULLS.fetch_add(1, Ordering::Relaxed);
    let part = kept.with_extension(format!("{pull}.part"));
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&part)?;
    Ok((part, file))
}

/// Why one request for part of a master brought less than it asked for.
enum Failed {
    /// The hub could not be reached, or the connection was lost. `in_order`
    /// says that the hub sends a master only from its start.
    Lost { why: String, in_order: bool },
    /// The hub's answer, or this machine's disk.
    Refused(String),
}

/// Removes a partial file on a blocking thread so async pull tasks do not run
/// synchronous filesystem unlinks on runtime worker threads.
async fn discard_async(path: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || discard(&path)).await;
}

/// Brings what has not come of a master, in the order its readers want it,
/// until it has all come.
async fn fetch(master: &Master) -> Result<(), CutOff> {
    let copy = &master.copy;
    let path = format!(
        "{}/{}/{}/{}",
        route::AUDIO,
        ritornel_contract::TrackId::from(master.appearance),
        copy.source_item_id,
        copy.revision
    );
    let mut writer = tokio::fs::File::options()
        .write(true)
        .open(&master.part)
        .await
        .map_err(|error| CutOff::Gone(error.to_string()))?;
    let mut brought = false;
    let mut failing: Option<Instant> = None;
    while let Some(range) = master
        .arriving
        .next()
        .map_err(|error| CutOff::Gone(error.to_string()))?
    {
        let token = master.through.token();
        let (came, done) = fetch_range(master, &path, range, &mut writer).await;
        if came > 0 {
            (brought, failing) = (true, None);
        }
        let Err(failed) = done else { continue };
        // Ended with the token it was asked with, which has been replaced.
        if master.through.token().hash() != token.hash() {
            continue;
        }
        match failed {
            Failed::Refused(why) => return Err(CutOff::Gone(why)),
            Failed::Lost { why, in_order } => {
                let since = *failing.get_or_insert_with(Instant::now);
                if !brought || in_order || since.elapsed() >= LOST_AFTER {
                    return Err(CutOff::Unreachable(why));
                }
                tokio::time::sleep(RETRY_AFTER).await;
            }
        }
    }
    writer
        .sync_all()
        .await
        .map_err(|error| CutOff::Gone(error.to_string()))
}

/// Brings `range` of a master, or leaves it for what a reader wants more. How
/// many bytes came, and why no more did, if it was neither.
async fn fetch_range(
    master: &Master,
    path: &str,
    range: Range<u64>,
    writer: &mut tokio::fs::File,
) -> (u64, Result<(), Failed>) {
    let asked = master.through.get_media_range(path, range).await;
    let mut media = match asked {
        Ok(media) => media,
        Err(error) => return (0, Err(range_failed(error, false))),
    };
    let (bytes, completed) = write_range(master, &mut media.body, writer).await;
    match completed {
        Ok(true) => {
            master.through.done_with(media);
            (bytes, Ok(()))
        }
        Ok(false) => (bytes, Ok(())),
        Err(error) => (bytes, Err(error)),
    }
}

fn range_failed(error: ritornel_client::Error, in_order: bool) -> Failed {
    match error {
        ritornel_client::Error::Transport(why) => Failed::Lost { why, in_order },
        other => Failed::Refused(other.to_string()),
    }
}

/// Sleeps until `until`, or pends forever when no drain deadline is active.
async fn drain_deadline(until: Option<tokio::time::Instant>) {
    match until {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Awaits the next chunk (or EOF) from `body`, abandoning early (`None`) when
/// the prioritized waiter needs bytes outside `at..end` and either more than
/// one search block remains or `DRAIN_WAIT` elapses before the drain finishes.
async fn next_range_chunk(
    master: &Master,
    body: &mut ritornel_client::Ranged,
    in_order: bool,
    at: u64,
    end: u64,
    drain_max: u64,
    drain_until: &mut Option<tokio::time::Instant>,
) -> Option<Result<Option<axum::body::Bytes>, ritornel_client::Error>> {
    loop {
        let wanted_elsewhere = !in_order && master.arriving.is_wanted_elsewhere(at, end);
        if wanted_elsewhere && end.saturating_sub(at) > drain_max {
            return None;
        }
        if wanted_elsewhere {
            drain_until.get_or_insert_with(|| tokio::time::Instant::now() + DRAIN_WAIT);
        }
        tokio::select! {
            chunk = body.chunk() => return Some(chunk),
            // A reader began waiting, or a newer waiter left and exposed an older one.
            () = master.arriving.wanted(), if !in_order && drain_until.is_none() => continue,
            () = drain_deadline(*drain_until) => {
                if master.arriving.is_wanted_elsewhere(at, end) {
                    return None;
                }
                *drain_until = None;
            }
        }
    }
}

/// Writes `body` into `writer`, publishing arrived ranges as chunks land and
/// holding back the final chunk's arrival until EOF is confirmed. Returns
/// `(arrived_bytes, Ok(true))` when the response body reached clean EOF
/// (reusable connection), or `Ok(false)` when abandoned early for a reader
/// waiting elsewhere.
async fn write_range(
    master: &Master,
    body: &mut ritornel_client::Ranged,
    writer: &mut tokio::fs::File,
) -> (u64, Result<bool, Failed>) {
    let size = master.copy.size_bytes;
    if body.total() != size {
        let why = format!(
            "the hub sent a master of {} bytes as one of {size}",
            body.total()
        );
        return (0, Err(Failed::Refused(why)));
    }
    // A hub of an older build sends the whole, whatever it is asked for, and
    // so in order.
    let in_order = body.is_whole();
    let actual = body.range();
    let (mut at, end) = (actual.start, actual.end);
    if let Err(error) = writer.seek(SeekFrom::Start(at)).await {
        return (0, Err(Failed::Refused(error.to_string())));
    }
    // Drain up to one search block to keep the connection reusable across seek
    // probes, bounded by `DRAIN_WAIT` if a reader waits elsewhere.
    let drain_max = master.arriving.block_bytes();
    let mut drain_until = None;
    let mut arrived_bytes = 0u64;
    let mut pending_final = None;
    while at < end {
        let Some(chunk) =
            next_range_chunk(master, body, in_order, at, end, drain_max, &mut drain_until).await
        else {
            return (arrived_bytes, Ok(false));
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                let why = "the hub sent less of a master than it said".to_owned();
                return (arrived_bytes, Err(Failed::Lost { why, in_order }));
            }
            Err(error) => return (arrived_bytes, Err(range_failed(error, in_order))),
        };
        let to = at + chunk.len() as u64;
        if to > end {
            let why = "the hub sent more of a master than it was asked for".to_owned();
            return (arrived_bytes, Err(Failed::Refused(why)));
        }
        // `tokio::fs::File::write_all` can return before its blocking write
        // completes; `flush` waits for that write and surfaces any I/O error
        // before publishing the range to `Arriving`.
        if let Err(error) = writer.write_all(&chunk).await {
            return (arrived_bytes, Err(Failed::Refused(error.to_string())));
        }
        if let Err(error) = writer.flush().await {
            return (arrived_bytes, Err(Failed::Refused(error.to_string())));
        }
        if to < end {
            master.arriving.arrived(at..to);
            arrived_bytes += to - at;
        } else {
            pending_final = Some(at..to);
        }
        at = to;
    }
    // Confirm the response body ended cleanly before marking the final bytes
    // arrived or returning the connection to the keep-alive pool. Abandoning
    // here drops `pending_final` so those bytes are fetched again cleanly.
    let eof_start = pending_final.as_ref().map_or(at, |range| range.start);
    let Some(eof) = next_range_chunk(
        master,
        body,
        in_order,
        eof_start,
        end,
        drain_max,
        &mut drain_until,
    )
    .await
    else {
        return (arrived_bytes, Ok(false));
    };
    match eof {
        Ok(None) => {
            if let Some(final_range) = pending_final {
                arrived_bytes += final_range.end - final_range.start;
                master.arriving.arrived(final_range);
            }
            (arrived_bytes, Ok(true))
        }
        Ok(Some(_)) => {
            let why = "the hub sent more of a master than it was asked for".to_owned();
            (arrived_bytes, Err(Failed::Refused(why)))
        }
        Err(error) => (arrived_bytes, Err(range_failed(error, in_order))),
    }
}

/// Keeps a master that has come whole, with what its bytes hash to, unless the
/// link it came through is over. Whether it was kept.
fn keep(master: &Master, index: &HubCache, ms: u64) -> bool {
    // Of what the file holds, so that the kept one is held to what was
    // written.
    let digest = match digest_of(&master.part) {
        Ok(digest) => digest,
        Err(error) => {
            warn!(%error, "a master pulled from the hub could not be read");
            return false;
        }
    };
    let promoted = master.through.while_linked(|| {
        if !master.promote()? {
            return Ok(false);
        }
        let name = file_name(&master.kept);
        for appearance in lock(&master.appearances).iter() {
            let digest = Some((name.clone(), digest.clone()));
            index.record_cached_copy(*appearance, master.copy.clone(), digest);
        }
        Ok::<_, std::io::Error>(true)
    });
    match promoted {
        Some(Ok(true)) => {}
        Some(Err(error)) => {
            warn!(%error, "a master pulled from the hub could not be kept");
            return false;
        }
        // Rejected, or of a link that is over.
        Some(Ok(false)) | None => return false,
    }
    let bytes = master.copy.size_bytes;
    index.record_pull(bytes, ms);
    info!(
        source_item = %master.copy.source_item_id,
        bytes,
        ms,
        "a master was pulled from the hub"
    );
    true
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::testing::Scratch;
    use crate::uplink::wait_tests::uplink;

    const TRACK: Id = Id::from_bytes([7; 16]);

    /// A master of 64 bytes to be kept in `scratch`, pulled through `through`,
    /// whole but for its name, and held by `masters` as one that comes.
    fn coming(masters: &Masters, scratch: &Scratch, through: &Arc<Uplink>) -> Arc<Master> {
        coming_with(masters, scratch, through, 0..64)
    }

    /// Like [`coming`], but marks only `arrived` as having come so callers can
    /// test both partial and whole masters before `keep` runs.
    fn coming_with(
        masters: &Masters,
        scratch: &Scratch,
        through: &Arc<Uplink>,
        arrived: Range<u64>,
    ) -> Arc<Master> {
        let copy = HubCopy {
            source_item_id: (Id::from_bytes([1; 16])).into(),
            revision: 1,
            audio_asset_id: (Id::from_bytes([2; 16])).into(),
            duration_ms: 1_000,
            size_bytes: 64,
            extension: "flac".to_owned(),
        };
        let kept = crate::hub_catalog::kept_path(scratch.path(), &copy);
        let (part, mut file) = partial(&kept).unwrap();
        file.write_all(&[5; 64]).unwrap();
        let arriving = Arriving::new(file, 64, 1).unwrap();
        arriving.arrived(arrived);
        let master = Arc::new(Master {
            copy,
            kept,
            part,
            arriving: Arc::new(arriving),
            through: Arc::clone(through),
            appearance: TRACK,
            appearances: Mutex::new(vec![TRACK]),
            stage: Mutex::new(Stage::Coming),
            cancel: tokio::sync::watch::Sender::new(false),
        });
        lock(&masters.pulling).push(Arc::clone(&master));
        master
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_master_rejected_as_it_is_kept_is_not_left_to_be_played() {
        let through = Arc::new(uplink());
        for round in 0..200 {
            let scratch = Scratch::new();
            let masters = Masters::default();
            let index = HubCache::open(None);
            let master = coming(&masters, &scratch, &through);
            let start = std::sync::Barrier::new(2);
            let keeps = std::thread::scope(|scope| {
                let keeping = scope.spawn(|| {
                    start.wait();
                    keep(&master, &index, 0)
                });
                start.wait();
                // Each first in some of the rounds.
                for _ in 0..round * 1_000 {
                    std::hint::spin_loop();
                }
                masters.let_go_of(&master.arriving, &master.kept);
                keeping.join().unwrap()
            });
            assert!(!master.kept.exists(), "kept: {keeps}");
            assert!(index.cached_copy(TRACK, scratch.path()).is_none());
        }
    }

    #[tokio::test]
    async fn a_master_rejected_before_or_after_it_is_kept_is_gone() {
        let through = Arc::new(uplink());
        for first in [true, false] {
            let scratch = Scratch::new();
            let masters = Masters::default();
            let index = HubCache::open(None);
            let master = coming(&masters, &scratch, &through);
            let reject = || masters.let_go_of(&master.arriving, &master.kept);
            if first {
                reject();
                assert!(!keep(&master, &index, 0));
            } else {
                assert!(keep(&master, &index, 0));
                assert!(master.kept.exists());
                reject();
            }
            assert!(!master.kept.exists());
        }
    }

    #[tokio::test]
    async fn a_master_cut_off_is_of_its_own_link_and_goes_with_it() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let (first, second) = (Arc::new(uplink()), Arc::new(uplink()));
        let master = coming(&masters, &scratch, &first);
        master.stopped(CutOff::Unreachable("the hub has gone".to_owned()));
        assert!(masters.of(TRACK, &first).is_some());
        // Another link's library may name a track the same.
        assert!(masters.of(TRACK, &second).is_none());
        masters.let_go_unlinked();
        assert!(master.part.exists());
        first.end();
        masters.let_go_unlinked();
        assert!(masters.of(TRACK, &first).is_none());
        assert!(lock(&masters.pulling).is_empty());
        assert!(!master.part.exists());
    }

    #[tokio::test]
    async fn a_master_the_player_has_left_is_let_go_of_unless_it_is_read_or_awaited() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let master = coming_with(&masters, &scratch, &through, 0..32);
        let read = Arc::clone(&master.arriving);
        masters.let_go_left(&[]);
        assert!(!master.is_rejected());
        drop(read);
        masters.let_go_left(&[TRACK]);
        assert!(!master.is_rejected());
        masters.let_go_left(&[Id::from_bytes([8; 16])]);
        assert!(master.is_rejected());
    }

    #[tokio::test]
    async fn whole_master_survives_leaving_while_syncing() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let index = HubCache::open(None);
        let master = coming(&masters, &scratch, &through);
        masters.let_go_left(&[]);
        masters.let_go_unread(&scratch.path().join("other.flac"));
        assert_eq!(lock(&masters.pulling).len(), 1);
        assert!(!master.is_rejected());
        assert!(master.part.exists());
        assert!(keep(&master, &index, 0));
        assert!(master.kept.exists());
    }

    #[tokio::test]
    async fn cut_off_whole_master_is_let_go_when_left() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let master = coming_with(&masters, &scratch, &through, 32..64);
        master.arriving.arrived(0..32);
        assert!(master.arriving.is_whole());
        master.stopped(CutOff::Unreachable("gone".to_owned()));
        masters.let_go_left(&[]);
        assert!(lock(&masters.pulling).is_empty());
        assert!(master.is_rejected());
        assert!(!master.part.exists());
    }

    #[tokio::test]
    async fn unplayable_whole_master_is_not_kept_when_left() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let master = coming(&masters, &scratch, &through);
        master.mark_unplayable();
        masters.let_go_left(&[]);
        assert!(master.is_rejected());
        assert!(!master.promote().unwrap());
        assert!(!master.kept.exists());
    }

    #[tokio::test]
    async fn unplayable_whole_master_is_not_promoted() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let index = HubCache::open(None);
        let master = coming(&masters, &scratch, &through);
        master.mark_unplayable();
        assert!(!keep(&master, &index, 0));
        assert!(!master.kept.exists());
        assert!(index.cached_copy(TRACK, scratch.path()).is_none());
    }

    #[tokio::test]
    async fn promoted_whole_master_marked_unplayable_is_discarded() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let index = HubCache::open(None);
        let master = coming(&masters, &scratch, &through);
        assert!(keep(&master, &index, 0));
        assert!(master.kept.exists());
        assert!(index.cached_copy(TRACK, scratch.path()).is_some());
        master.mark_unplayable();
        assert!(!master.kept.exists());
        assert!(index.cached_copy(TRACK, scratch.path()).is_none());
    }

    #[tokio::test]
    async fn unplayable_master_is_not_resumed_after_stopped() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let master = coming(&masters, &scratch, &through);
        master.mark_unplayable();
        assert!(master.is_fetching());
        master.stopped(CutOff::Unreachable("gone".to_owned()));
        assert!(!master.is_fetching());
        assert!(!master.goes_on());
        assert!(!master.promote().unwrap());
        assert!(masters.wait_for_others(&scratch.path().join("other.flac"), &|| false));
        masters.let_go_left(&[]);
        assert!(lock(&masters.pulling).is_empty());
        assert!(master.is_rejected());
        assert!(!master.part.exists());

        let cut = coming(&masters, &scratch, &through);
        cut.stopped(CutOff::Unreachable("gone".to_owned()));
        cut.mark_unplayable();
        assert!(!cut.is_fetching());
        assert!(!cut.goes_on());
    }

    #[tokio::test]
    async fn pull_skips_rejected_entry_for_active_one() {
        let scratch = Scratch::new();
        let masters = Arc::new(Masters::default());
        let through = Arc::new(uplink());
        let index = Arc::new(HubCache::open(None));
        let rejected = coming(&masters, &scratch, &through);
        rejected.reject();
        let active = coming(&masters, &scratch, &through);
        let other = Id::from_bytes([8; 16]);
        let pulled = masters
            .pull(other, &active.copy, &active.kept, &through, &index)
            .unwrap();
        assert!(Arc::ptr_eq(&pulled, &active));
    }

    /// A fresh unarrived master in `scratch` ready for `write_range` tests.
    fn ranged_master(
        scratch: &Scratch,
        size: u64,
        duration_ms: i64,
        extension: &str,
    ) -> (Master, File, Arc<Arriving>) {
        let through = Arc::new(uplink());
        let copy = HubCopy {
            source_item_id: (Id::from_bytes([1; 16])).into(),
            revision: 1,
            audio_asset_id: (Id::from_bytes([2; 16])).into(),
            duration_ms,
            size_bytes: size,
            extension: extension.to_owned(),
        };
        let kept = crate::hub_catalog::kept_path(scratch.path(), &copy);
        let (part, file) = partial(&kept).unwrap();
        let writer = file.try_clone().unwrap();
        let arriving = Arc::new(Arriving::new(file, size, 1).unwrap());
        let master = Master {
            copy,
            kept,
            part,
            arriving: Arc::clone(&arriving),
            through,
            appearance: TRACK,
            appearances: Mutex::new(vec![TRACK]),
            stage: Mutex::new(Stage::Coming),
            cancel: tokio::sync::watch::Sender::new(false),
        };
        (master, writer, arriving)
    }

    #[tokio::test]
    async fn range_eof_failure_holds_back_final_arrival_until_clean_end() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);
        for (raw_response, expect_complete) in [
            // All 4 bytes arrive, then the connection drops before the terminating chunk.
            (
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/4\r\ntransfer-encoding: chunked\r\n\r\n4\r\nabcd\r\n",
                false,
            ),
            // Clean chunked termination marks the range arrived and complete.
            (
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/4\r\ntransfer-encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n",
                true,
            ),
        ] {
            let scratch = Scratch::new();
            let (master, writer, arriving) = ranged_master(&scratch, 4, 1_000, "flac");
            let mut writer = tokio::fs::File::from_std(writer);

            let (ours, mut theirs) = tokio::io::duplex(4096);
            let server = async {
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    req.push(theirs.read_u8().await.unwrap());
                }
                theirs.write_all(raw_response.as_bytes()).await.unwrap();
                let _ = theirs.shutdown().await;
            };
            let client = async {
                let mut conn = ritornel_client::Connection::over(ours, endpoint)
                    .await
                    .unwrap();
                let mut ranged = conn
                    .get_range("/v1/audio", &ritornel_client::Credential::new("test"), 0..4)
                    .await
                    .unwrap();
                write_range(&master, &mut ranged, &mut writer).await
            };
            let ((bytes, result), ()) = tokio::join!(client, server);
            if expect_complete {
                assert_eq!(bytes, 4);
                assert!(matches!(result, Ok(true)));
                assert_eq!(arriving.next().unwrap(), None);
            } else {
                assert_eq!(bytes, 0);
                assert!(matches!(result, Err(Failed::Lost { .. })));
                assert_eq!(arriving.next().unwrap(), Some(0..4));
            }
        }
    }

    #[tokio::test]
    async fn promoted_master_stays_protected_by_pulling_kept_until_ended() {
        let scratch = Scratch::new();
        let masters = Masters::default();
        let through = Arc::new(uplink());
        let master = coming(&masters, &scratch, &through);
        // Simulate promotion finishing before `record_cached_copy` and `whole`
        // push complete: the file is on disk at `kept` while still in `pulling`.
        assert!(master.promote().unwrap());
        assert!(master.kept.exists());

        let keep = masters.pulling_kept();
        assert_eq!(keep, vec![master.kept.clone()]);
        let deferred = crate::hub_catalog::trim(scratch.path(), 1, &keep);
        assert!(master.kept.exists());
        assert_eq!(deferred, vec![master.kept.clone()]);

        masters.ended(&master);
        assert!(masters.pulling_kept().is_empty());
    }

    /// Valid WAV header padded to `len` bytes for a 64-second mono 8 kHz stream.
    fn wav_head_chunk(len: usize, data_bytes: u32) -> Vec<u8> {
        let mut head = Vec::with_capacity(len);
        for part in [
            &b"RIFF"[..],
            &(36 + data_bytes).to_le_bytes(),
            b"WAVEfmt ",
            &16_u32.to_le_bytes(),
            &1_u16.to_le_bytes(),
            &1_u16.to_le_bytes(),
            &8_000_u32.to_le_bytes(),
            &16_000_u32.to_le_bytes(),
            &2_u16.to_le_bytes(),
            &16_u16.to_le_bytes(),
            b"data",
            &data_bytes.to_le_bytes(),
        ] {
            head.extend_from_slice(part);
        }
        head.resize(len, 0);
        head
    }

    async fn run_drain_boundary(extra_after_block: usize, expect_reusable: bool) {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);
        let first_chunk = 16 * 1024usize;
        let data_bytes = 64 * 16_000u32;
        let total = 44 + u64::from(data_bytes);
        let scratch = Scratch::new();
        let (master, writer, arriving) = ranged_master(&scratch, total, 64_000, "wav");
        let mut writer = tokio::fs::File::from_std(writer);
        let range_len = first_chunk + arriving.block_bytes() as usize + extra_after_block;
        let first_bytes = wav_head_chunk(first_chunk, data_bytes);

        let (ours, mut theirs) = tokio::io::duplex(256 * 1024);
        let (jumped_tx, jumped_rx) = tokio::sync::oneshot::channel::<()>();
        let server = async move {
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(theirs.read_u8().await.unwrap());
            }
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 content-range: bytes 0-{}/{total}\r\n\
                 content-length: {range_len}\r\n\r\n",
                range_len - 1
            );
            theirs.write_all(head.as_bytes()).await.unwrap();
            theirs.write_all(&first_bytes).await.unwrap();
            theirs.flush().await.unwrap();
            let _ = jumped_rx.await;
            if expect_reusable {
                theirs
                    .write_all(&vec![0u8; range_len - first_chunk])
                    .await
                    .unwrap();
                theirs.flush().await.unwrap();
            }
            let _ = theirs.shutdown().await;
        };

        let keep_waiting = Arc::new(AtomicBool::new(true));
        let reader_waiting = Arc::clone(&keep_waiting);
        let reader_arriving = Arc::clone(&arriving);
        let reader = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while reader_arriving
                .next()
                .ok()
                .flatten()
                .is_none_or(|r| r.start < first_chunk as u64)
            {
                assert!(Instant::now() < deadline, "first chunk never arrived");
                if !reader_waiting.load(Ordering::SeqCst) {
                    return ritornel_playback::Readied::Unwanted;
                }
                // sleep: wait until the whole first chunk is published before seeking.
                std::thread::sleep(Duration::from_millis(5));
            }
            // Seeks to 40 s (~640 KiB), well beyond NEAR of `0..range_len`.
            ritornel_playback::ready(
                Path::new("jump.wav"),
                &reader_arriving,
                (40_000, 100),
                move || reader_waiting.load(Ordering::SeqCst),
            )
        });

        let waiter_arriving = Arc::clone(&arriving);
        let wait_for_jump = async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !waiter_arriving.is_wanted_elsewhere(first_chunk as u64, range_len as u64) {
                assert!(Instant::now() < deadline, "reader never waited elsewhere");
                // sleep: poll so Arriving's single-waiter Notify stays for write_range.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = jumped_tx.send(());
        };

        let client = async {
            let mut conn = ritornel_client::Connection::over(ours, endpoint)
                .await
                .unwrap();
            let mut ranged = conn
                .get_range(
                    "/v1/audio",
                    &ritornel_client::Credential::new("test"),
                    0..range_len as u64,
                )
                .await
                .unwrap();
            write_range(&master, &mut ranged, &mut writer).await
        };

        let outcome = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(client, server, wait_for_jump)
        })
        .await;
        keep_waiting.store(false, Ordering::SeqCst);
        arriving.cut_off("done".to_owned());
        let _ = reader.await;

        let ((bytes, result), (), ()) = outcome.expect("drain boundary test timed out");
        if expect_reusable {
            assert_eq!(bytes, range_len as u64);
            assert!(matches!(result, Ok(true)));
        } else {
            assert_eq!(bytes, first_chunk as u64);
            assert!(matches!(result, Ok(false)));
        }
    }

    #[tokio::test]
    async fn write_range_drains_at_block_limit() {
        run_drain_boundary(0, true).await;
    }

    #[tokio::test]
    async fn write_range_abandons_above_block_limit() {
        run_drain_boundary(1, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn write_range_abandons_stalled_drain_when_reader_waits_elsewhere() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);
        let first_chunk = 16 * 1024usize;
        let data_bytes = 64 * 16_000u32;
        let total = 44 + u64::from(data_bytes);
        let scratch = Scratch::new();
        let (master, mut writer, arriving) = ranged_master(&scratch, total, 64_000, "wav");
        let head_bytes = wav_head_chunk(first_chunk, data_bytes);
        writer.write_all(&head_bytes).unwrap();
        let mut writer = tokio::fs::File::from_std(writer);
        arriving.arrived(0..first_chunk as u64);

        let keep_waiting = Arc::new(AtomicBool::new(true));
        let reader_waiting = Arc::clone(&keep_waiting);
        let reader_arriving = Arc::clone(&arriving);
        let reader = std::thread::spawn(move || {
            ritornel_playback::ready(
                Path::new("jump.wav"),
                &reader_arriving,
                (40_000, 100),
                move || reader_waiting.load(Ordering::SeqCst),
            )
        });
        let end = first_chunk as u64 + arriving.block_bytes();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !arriving.is_wanted_elsewhere(first_chunk as u64, end) {
            assert!(Instant::now() < deadline, "reader never waited elsewhere");
            // sleep: wait for background reader thread to register its seek wait.
            std::thread::sleep(Duration::from_millis(5));
        }

        let start = tokio::time::Instant::now();
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = async move {
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(theirs.read_u8().await.unwrap());
            }
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\n\
                 content-range: bytes {first_chunk}-{}/{total}\r\n\
                 content-length: {}\r\n\r\n",
                end - 1,
                end - first_chunk as u64
            );
            theirs.write_all(head.as_bytes()).await.unwrap();
            theirs.flush().await.unwrap();
            // Stall without sending body bytes until client abandons.
            let _ = done_rx.await;
        };
        let client = async {
            let mut conn = ritornel_client::Connection::over(ours, endpoint)
                .await
                .unwrap();
            let mut ranged = conn
                .get_range(
                    "/v1/audio",
                    &ritornel_client::Credential::new("test"),
                    first_chunk as u64..end,
                )
                .await
                .unwrap();
            let outcome = write_range(&master, &mut ranged, &mut writer).await;
            let _ = done_tx.send(());
            outcome
        };
        let ((bytes, result), ()) = tokio::join!(client, server);
        let elapsed = start.elapsed();

        keep_waiting.store(false, Ordering::SeqCst);
        arriving.cut_off("done".to_owned());
        let _ = reader.join();

        assert_eq!(bytes, 0);
        assert!(matches!(result, Ok(false)));
        assert!(elapsed >= DRAIN_WAIT, "elapsed={elapsed:?}");
        assert!(elapsed < Duration::from_secs(10), "elapsed={elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn write_range_abandons_after_cancelling_newer_waiter_including_eof() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);
        let first_chunk = 16 * 1024usize;
        let data_bytes = 64 * 16_000u32;
        let total = 44 + u64::from(data_bytes);

        for stall_at_eof in [false, true] {
            let scratch = Scratch::new();
            let (master, mut writer, arriving) = ranged_master(&scratch, total, 64_000, "wav");
            let head_bytes = wav_head_chunk(first_chunk, data_bytes);
            writer.write_all(&head_bytes).unwrap();
            let mut writer = tokio::fs::File::from_std(writer);
            arriving.arrived(0..first_chunk as u64);
            // Mark the tail arrived so Symphonia's ID3v1 probe finishes and
            // each reader blocks at its actual seek target.
            arriving.arrived(total - 1024..total);

            // Older waiter at 40 s (~640 KiB), distant from the range below.
            let keep_older = Arc::new(AtomicBool::new(true));
            let older_flag = Arc::clone(&keep_older);
            let older_arriving = Arc::clone(&arriving);
            let older = std::thread::spawn(move || {
                ritornel_playback::ready(
                    Path::new("older.wav"),
                    &older_arriving,
                    (40_000, 100),
                    move || older_flag.load(Ordering::SeqCst),
                )
            });
            let end = first_chunk as u64 + arriving.block_bytes();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !arriving.is_wanted_elsewhere(first_chunk as u64, end) {
                assert!(Instant::now() < deadline, "older waiter never registered");
                // sleep: wait for older background reader thread to register.
                std::thread::sleep(Duration::from_millis(5));
            }

            // Newer waiter at 1 s (~16 KiB), inside the range `first_chunk..end`,
            // temporarily masking the older distant waiter.
            let keep_newer = Arc::new(AtomicBool::new(true));
            let newer_flag = Arc::clone(&keep_newer);
            let newer_arriving = Arc::clone(&arriving);
            let newer = std::thread::spawn(move || {
                ritornel_playback::ready(
                    Path::new("newer.wav"),
                    &newer_arriving,
                    (1_000, 100),
                    move || newer_flag.load(Ordering::SeqCst),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while arriving.is_wanted_elsewhere(first_chunk as u64, end) {
                assert!(Instant::now() < deadline, "newer waiter never masked older");
                // sleep: wait for newer background reader thread to register.
                std::thread::sleep(Duration::from_millis(5));
            }
            // Drain any pending Notify permit so cancellation must wake `write_range`.
            let _ = tokio::time::timeout(Duration::from_millis(1), arriving.wanted()).await;

            let range_len = if stall_at_eof {
                4u64
            } else {
                arriving.block_bytes()
            };
            let range_end = first_chunk as u64 + range_len;
            let start = tokio::time::Instant::now();
            let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel::<()>();
            let server = async move {
                let mut req = Vec::new();
                while !req.ends_with(b"\r\n\r\n") {
                    req.push(theirs.read_u8().await.unwrap());
                }
                let head = if stall_at_eof {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\n\
                         content-range: bytes {first_chunk}-{}/{total}\r\n\
                         transfer-encoding: chunked\r\n\r\n4\r\nabcd\r\n",
                        range_end - 1
                    )
                } else {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\n\
                         content-range: bytes {first_chunk}-{}/{total}\r\n\
                         content-length: {range_len}\r\n\r\n",
                        range_end - 1
                    )
                };
                theirs.write_all(head.as_bytes()).await.unwrap();
                theirs.flush().await.unwrap();
                let _ = stalled_tx.send(());
                let _ = done_rx.await;
            };
            let cancel_newer = async {
                let _ = stalled_rx.await;
                // Let `write_range` park inside `select!` before cancelling the newer waiter.
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                keep_newer.store(false, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(10);
                while !arriving.is_wanted_elsewhere(first_chunk as u64, range_end) {
                    assert!(
                        Instant::now() < deadline,
                        "older waiter never regained priority"
                    );
                    // sleep: wait for cancelled reader thread to exit `read_at`.
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let client = async {
                let mut conn = ritornel_client::Connection::over(ours, endpoint)
                    .await
                    .unwrap();
                let mut ranged = conn
                    .get_range(
                        "/v1/audio",
                        &ritornel_client::Credential::new("test"),
                        first_chunk as u64..range_end,
                    )
                    .await
                    .unwrap();
                let outcome = write_range(&master, &mut ranged, &mut writer).await;
                let _ = done_tx.send(());
                outcome
            };
            let ((bytes, result), (), ()) = tokio::join!(client, server, cancel_newer);
            let elapsed = start.elapsed();

            keep_older.store(false, Ordering::SeqCst);
            arriving.cut_off("done".to_owned());
            let _ = newer.join();
            let _ = older.join();

            assert_eq!(bytes, 0, "stall_at_eof={stall_at_eof}");
            assert!(matches!(result, Ok(false)), "stall_at_eof={stall_at_eof}");
            assert!(elapsed >= DRAIN_WAIT, "elapsed={elapsed:?}");
            assert!(elapsed < Duration::from_secs(10), "elapsed={elapsed:?}");
        }
    }

    #[tokio::test]
    async fn write_range_flushes_chunks_before_publishing_and_withholds_failed_writes() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);
        let scratch = Scratch::new();
        let (master, _initial_writer, arriving) = ranged_master(&scratch, 24, 1_000, "flac");
        let mut writer = tokio::fs::File::options()
            .write(true)
            .open(&master.part)
            .await
            .unwrap();

        let (ours, mut theirs) = tokio::io::duplex(4096);
        let (chunk1_checked_tx, chunk1_checked_rx) = tokio::sync::oneshot::channel::<()>();
        let server = async move {
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(theirs.read_u8().await.unwrap());
            }
            let head_and_first = "HTTP/1.1 206 Partial Content\r\n\
                                  content-range: bytes 8-23/24\r\n\
                                  transfer-encoding: chunked\r\n\r\n\
                                  8\r\nabcdefgh\r\n";
            theirs.write_all(head_and_first.as_bytes()).await.unwrap();
            theirs.flush().await.unwrap();
            // Hold back the second chunk until the observer confirms the first
            // chunk is both published in `Arriving` and readable on disk.
            chunk1_checked_rx.await.unwrap();
            theirs
                .write_all(b"8\r\nijklmnop\r\n0\r\n\r\n")
                .await
                .unwrap();
            let _ = theirs.shutdown().await;
        };
        let observer = {
            let arriving = Arc::clone(&arriving);
            let part = master.part.clone();
            async move {
                let deadline = Instant::now() + Duration::from_secs(60);
                while arriving.next().unwrap() != Some(0..8) {
                    assert!(Instant::now() < deadline, "first chunk was never published");
                    // sleep: poll `Arriving::next` without consuming its waiter Notify.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let on_disk = std::fs::read(&part).unwrap();
                assert_eq!(&on_disk[..8], &[0; 8]);
                assert_eq!(&on_disk[8..16], b"abcdefgh");
                let _ = chunk1_checked_tx.send(());
            }
        };
        let client = async {
            let mut conn = ritornel_client::Connection::over(ours, endpoint)
                .await
                .unwrap();
            let mut ranged = conn
                .get_range(
                    "/v1/audio",
                    &ritornel_client::Credential::new("test"),
                    8..24,
                )
                .await
                .unwrap();
            write_range(&master, &mut ranged, &mut writer).await
        };
        let ((bytes, result), (), ()) = tokio::join!(client, server, observer);
        assert_eq!(bytes, 16);
        assert!(matches!(result, Ok(true)));
        writer.sync_all().await.unwrap();
        let on_disk = std::fs::read(&master.part).unwrap();
        assert_eq!(&on_disk[8..24], b"abcdefghijklmnop");

        // A failed write (read-only handle) returns `Refused` and leaves the
        // range unpublished in `Arriving`.
        let (fail_master, _fail_init, fail_arriving) = ranged_master(&scratch, 16, 1_000, "flac");
        let mut readonly = tokio::fs::File::open(&fail_master.part).await.unwrap();
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let fail_server = async move {
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(theirs.read_u8().await.unwrap());
            }
            let raw = "HTTP/1.1 206 Partial Content\r\n\
                       content-range: bytes 0-7/16\r\n\
                       content-length: 8\r\n\r\n\
                       abcdefgh";
            theirs.write_all(raw.as_bytes()).await.unwrap();
            let _ = theirs.shutdown().await;
        };
        let fail_client = async {
            let mut conn = ritornel_client::Connection::over(ours, endpoint)
                .await
                .unwrap();
            let mut ranged = conn
                .get_range("/v1/audio", &ritornel_client::Credential::new("test"), 0..8)
                .await
                .unwrap();
            write_range(&fail_master, &mut ranged, &mut readonly).await
        };
        let ((fail_bytes, fail_result), ()) = tokio::join!(fail_client, fail_server);
        assert_eq!(fail_bytes, 0);
        assert!(matches!(fail_result, Err(Failed::Refused(_))));
        assert!(fail_arriving.is_empty());

        discard_async(master.part.clone()).await;
        assert!(!master.part.exists());
    }
}
