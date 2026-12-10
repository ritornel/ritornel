//! Encodes and the tagged copies made from them. Only the callers await
//! dependencies. A worker never waits for another encode, a copy, or a free
//! worker.

mod workers;

use super::cache::Object;
use super::{
    Artwork, AudioAsset, CacheEntry, Codec, Derivative, Encoder, EncoderId, GainTags, Package,
    PackageSource, Pcm, Pin, PinOwner, Priority, Profile, ReplayGain, Tags, TranscodeCache,
};
use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use futures_util::{StreamExt, stream};
use ritornel_audio::FileFacts;
use ritornel_store::{Error, Id, JobCancel, ServerStore};
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use workers::{JoinWorkers, Workers};

/// How many tagged copies stand at once: the few ahead of the device being
/// written. Each is as large as the file it is of.
const PREPARED: usize = 4;

/// The most actions of a sync a window holds. Every transfer of a window
/// stands at once, so it is no more than may, with one left for another
/// device's.
pub const SYNC_WINDOW: usize = 3;
const _: () = assert!(SYNC_WINDOW < PREPARED);

#[derive(Clone, Debug)]
pub struct Master {
    pub path: PathBuf,
    pub asset: AudioAsset,
    pub facts: FileFacts,
    /// Its ReplayGain, as the scan read it. `None` when that has not been
    /// read.
    pub gain: Option<GainTags>,
}

/// The selected backend and its identity from the startup probe.
#[derive(Clone)]
pub struct Encoding {
    pub backend: Arc<dyn Encoder>,
    pub id: EncoderId,
    pub profile: Profile,
}

impl fmt::Debug for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoding")
            .field("id", &self.id)
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl Encoding {
    fn derivative(&self, master: &Master) -> Result<Object, Error> {
        if !self.backend.supports(self.profile) {
            return Err(Error::Invalid("unsupported encoder profile"));
        }
        let gain_tags = match master.gain {
            Some(gain) => gain,
            None if self.profile.dsp.replay_gain == ReplayGain::Off => GainTags::default(),
            None => {
                return Err(Error::Invalid(
                    "the master's ReplayGain has not been read yet",
                ));
            }
        };
        Derivative {
            asset: master.asset,
            encoder: &self.id,
            profile: self.profile,
            gain_tags,
        }
        .object()
    }
}

/// An immutable source picture and the longest side it is embedded at.
#[derive(Clone, Debug)]
pub struct Cover {
    bytes: Arc<[u8]>,
    max_side: u32,
}

impl Cover {
    pub fn new(bytes: Arc<[u8]>, max_side: u32) -> Self {
        Self { bytes, max_side }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Packaging {
    pub tags: Tags,
    pub cover: Option<Cover>,
    pub id3v1: bool,
    pub minimal_id3: bool,
}

impl Packaging {
    fn package(&self) -> Package<'_> {
        Package {
            tags: &self.tags,
            artwork: self.cover.as_ref().map(|c| Artwork {
                bytes: &c.bytes,
                max_side: c.max_side,
            }),
            id3v1: self.id3v1,
            minimal_id3: self.minimal_id3,
        }
    }
}

/// One encode to have in the cache.
#[derive(Clone, Debug)]
pub struct EncodeItem {
    pub master: Master,
    pub encoding: Encoding,
}

/// Where a tagged copy's audio comes from. The caller selects the master and
/// the output using the source policy.
#[derive(Clone, Debug)]
pub enum TransferAudio {
    Encode(Encoding),
    /// The master's own, read directly.
    PassThrough(Codec),
}

/// One tagged copy to make.
#[derive(Clone, Debug)]
pub struct TransferItem {
    pub master: Master,
    pub audio: TransferAudio,
    pub packaging: Arc<Packaging>,
}

struct Lease {
    entry: CacheEntry,
    pin: Pin,
    context: Arc<Context>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let (cache, store, pin) = (
            self.context.cache.clone(),
            self.context.store.clone(),
            self.pin,
        );
        let error = self.context.release_error.clone();
        self.context.index.release(move || {
            if let Err(failed) = cache.release(&store, pin.id)
                && let Ok(mut guard) = error.lock()
            {
                guard.get_or_insert(failed);
            }
        });
    }
}

type ResultEntry = Result<Arc<Lease>, Arc<Error>>;
type Pending = BoxFuture<'static, ResultEntry>;
type Keys = Mutex<HashMap<blake3::Hash, Weak<KeyWork>>>;

struct KeyWork {
    key: blake3::Hash,
    keys: Arc<Keys>,
    future: Mutex<Option<WeakShared<Pending>>>,
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Elevated when an interactive caller starts or joins this flight.
    interactive: AtomicBool,
}

impl KeyWork {
    fn priority(&self, base: Priority) -> Priority {
        if base == Priority::Interactive || self.interactive.load(Ordering::Acquire) {
            Priority::Interactive
        } else {
            Priority::Background
        }
    }
}

impl Drop for KeyWork {
    fn drop(&mut self) {
        if let Ok(mut keys) = self.keys.lock()
            && keys
                .get(&self.key)
                .is_some_and(|w| std::ptr::eq(w.as_ptr(), self))
        {
            keys.remove(&self.key);
        }
    }
}

#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Context {
    store: Arc<ServerStore>,
    cache: Arc<TranscodeCache>,
    keys: Arc<Keys>,
    workers: Workers,
    index: Workers,
    release_error: Arc<Mutex<Option<Error>>>,
    prepared: Arc<Semaphore>,
    /// For a test: run on the worker that makes the next copy, before it.
    #[cfg(test)]
    before_copy: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Context {
    /// Weak references in the registry let the last waiter drop the shared
    /// future, including its upstream wait and its worker cancellation guard.
    fn flight<F: Future<Output = ResultEntry> + Send + 'static>(
        &self,
        key: blake3::Hash,
        priority: Priority,
        make: impl FnOnce(Arc<KeyWork>) -> F,
    ) -> Shared<Pending> {
        let slot = {
            let Ok(mut keys) = self.keys.lock() else {
                return futures_util::future::ready(Err(Arc::new(Error::Io(io::Error::other(
                    "flight registry lock poisoned",
                )))))
                .boxed()
                .shared();
            };
            if let Some(slot) = keys.get(&key).and_then(Weak::upgrade) {
                slot
            } else {
                let slot = Arc::new(KeyWork {
                    key,
                    keys: self.keys.clone(),
                    future: Mutex::default(),
                    gate: Arc::default(),
                    interactive: AtomicBool::new(priority == Priority::Interactive),
                });
                keys.insert(key, Arc::downgrade(&slot));
                slot
            }
        };
        let Ok(mut current) = slot.future.lock() else {
            return futures_util::future::ready(Err(Arc::new(Error::Io(io::Error::other(
                "flight future lock poisoned",
            )))))
            .boxed()
            .shared();
        };
        if let Some(running) = current.as_ref().and_then(WeakShared::upgrade)
            && !matches!(running.peek(), Some(Err(_)))
        {
            if priority == Priority::Interactive {
                slot.interactive.store(true, Ordering::Release);
                self.index.promote(key);
                self.workers.promote(key);
            }
            return running;
        }
        slot.interactive
            .store(priority == Priority::Interactive, Ordering::Release);
        let running = make(slot.clone()).boxed().shared();
        *current = running.downgrade();
        running
    }

    fn derivative(
        self: &Arc<Self>,
        master: Master,
        encoding: Encoding,
        object: Object,
        priority: Priority,
    ) -> Shared<Pending> {
        let ctx = self.clone();
        self.flight(object.key, priority, move |slot| async move {
            if let Some(hit) = ctx.lookup(slot.clone(), object, priority).await? {
                return Ok(hit);
            }
            let effective_slot = slot.clone();
            ctx.ensure(slot, object, priority, move |out, cancel| {
                let effective = effective_slot.priority(priority);
                let pcm = Pcm::open(&master.path, Some(master.facts))?
                    .known_as(master.asset, master.gain.unwrap_or_default());
                encoding
                    .backend
                    .encode(pcm, encoding.profile, object.key, out, cancel, effective)
            })
            .await
        })
    }

    async fn encode(self: &Arc<Self>, item: EncodeItem, priority: Priority) -> ResultEntry {
        let EncodeItem { master, encoding } = item;
        let object = encoding.derivative(&master)?;
        self.derivative(master, encoding, object, priority).await
    }

    /// A place among the copies that stand, waited for while all are taken.
    async fn slot(&self) -> Result<Slot, Error> {
        let permit = self.prepared.clone().acquire_owned().await;
        permit.map_err(|_| Error::Io(io::Error::other("transcode pool is closed")))
    }

    fn pin(&self) -> Result<Pin, Error> {
        Ok(Pin {
            id: self.store.new_id()?,
            owner: PinOwner::SyncBatch,
        })
    }

    fn lease(self: &Arc<Self>, pin: Pin, entry: CacheEntry) -> Arc<Lease> {
        Arc::new(Lease {
            context: self.clone(),
            pin,
            entry,
        })
    }

    async fn ensure(
        self: &Arc<Self>,
        slot: Arc<KeyWork>,
        object: Object,
        priority: Priority,
        produce: impl FnOnce(&std::path::Path, &AtomicBool) -> std::io::Result<()> + Send + 'static,
    ) -> ResultEntry {
        let ctx = self.clone();
        Ok(self
            .workers
            .run(Some(slot), priority, move |cancel| {
                let pin = ctx.pin()?;
                let entry = ctx
                    .cache
                    .ensure(&ctx.store, object, pin, cancel, |out| produce(out, cancel))?;
                Ok(ctx.lease(pin, entry))
            })
            .await?)
    }

    async fn lookup(
        self: &Arc<Self>,
        slot: Arc<KeyWork>,
        object: Object,
        priority: Priority,
    ) -> Result<Option<Arc<Lease>>, Error> {
        let ctx = self.clone();
        self.index
            .run(Some(slot), priority, move |_| {
                let pin = ctx.pin()?;
                let hit = ctx.cache.lookup(&ctx.store, object, pin)?;
                Ok(hit.map(|entry| ctx.lease(pin, entry)))
            })
            .await
    }
}

/// Keeps a cached object pinned while a response is being sent.
pub struct Transfer {
    lease: Arc<Lease>,
    // A response owns its body. Release the pin before the last owner can join the index thread.
    _pool: Arc<TranscodePool>,
}
impl Transfer {
    pub fn entry(&self) -> &CacheEntry {
        &self.lease.entry
    }
}
impl fmt::Debug for Transfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.entry().fmt(f)
    }
}

/// One encode in the cache, held there until it is dropped.
pub struct Encoded<'pool> {
    lease: Arc<Lease>,
    _pool: std::marker::PhantomData<&'pool TranscodePool>,
}

impl Encoded<'_> {
    pub fn entry(&self) -> &CacheEntry {
        &self.lease.entry
    }
}

impl fmt::Debug for Encoded<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.entry().fmt(f)
    }
}

/// The place of one of the few copies that may stand at once. It is given
/// up when the transfer and every reader have let its file go.
type Slot = OwnedSemaphorePermit;

/// The folder a tagged copy is in, removed with it.
#[derive(Debug)]
struct Scratch {
    // Removed before the slot it stands in is given up.
    folder: tempfile::TempDir,
    slot: Slot,
}

impl Scratch {
    fn file(&self) -> PathBuf {
        self.folder.path().join("audio.part")
    }
}

/// What a tagged copy is made from, kept to make it again.
struct Recipe {
    master: Master,
    audio: RecipeAudio,
    packaging: Arc<Packaging>,
}

enum RecipeAudio {
    /// Held in the cache for as long as the transfer is.
    Encode(Arc<Lease>),
    PassThrough(Codec),
}

struct Made {
    scratch: Scratch,
    bytes: u64,
    digest: blake3::Hash,
    sampled: blake3::Hash,
}

impl Recipe {
    fn source(&self) -> PackageSource<'_> {
        match &self.audio {
            RecipeAudio::Encode(lease) => PackageSource::Derivative(&lease.entry),
            RecipeAudio::PassThrough(codec) => PackageSource::Master {
                asset: self.master.asset,
                path: &self.master.path,
                facts: self.master.facts,
                codec: *codec,
            },
        }
    }

    fn make(&self, cache: &TranscodeCache, slot: Slot, cancel: &AtomicBool) -> Result<Made, Error> {
        let scratch = Scratch {
            folder: cache.scratch().map_err(Error::Io)?,
            slot,
        };
        let path = scratch.file();
        self.packaging
            .package()
            .write(self.source(), &path, cancel)
            .map_err(Error::Io)?;
        let mut file = File::open(&path).map_err(Error::Io)?;
        let (bytes, digest, sampled) =
            super::cache::hashes(&mut file, cancel).map_err(Error::Io)?;
        Ok(Made {
            scratch,
            bytes,
            digest,
            sampled,
        })
    }

    /// Whether the master is no longer the file that was scanned.
    fn master_changed(&self) -> bool {
        matches!(self.audio, RecipeAudio::PassThrough(_))
            && std::fs::metadata(&self.master.path)
                .map_or(true, |now| FileFacts::of(&now) != self.master.facts)
    }
}

/// Why a transfer's bytes cannot be read.
#[derive(Debug)]
pub enum TransferError {
    /// What it was made from has changed: what would be made now is not
    /// what was promised.
    Changed,
    /// Making it again failed.
    Engine(Arc<Error>),
}

impl TransferError {
    fn engine(error: Error) -> Self {
        Self::Engine(Arc::new(error))
    }
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed => f.write_str("what the transfer was made from has changed"),
            Self::Engine(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Changed => None,
            Self::Engine(error) => Some(error.as_ref()),
        }
    }
}

/// A tagged copy made for one transfer: an exact length and digest, and as
/// many readers as are asked for. The file behind it, and its place among
/// the few that stand at once, go when the transfer and the last of its
/// readers have, and the hold on its encode with the transfer.
pub struct PreparedTransfer {
    id: Id,
    codec: Codec,
    bytes: u64,
    digest: blake3::Hash,
    sampled: blake3::Hash,
    /// The copy that stands. `None` from when a lost one is found until it is
    /// made again.
    scratch: Mutex<Option<Arc<Scratch>>>,
    /// Held by whoever makes a lost copy again, so that the rest read that.
    again: tokio::sync::Mutex<()>,
    recipe: Arc<Recipe>,
    // The hold on the encode is let go before the last owner can join the
    // index thread.
    pool: Arc<TranscodePool>,
}

impl PreparedTransfer {
    pub fn id(&self) -> Id {
        self.id
    }
    pub fn codec(&self) -> Codec {
        self.codec
    }
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    pub fn digest(&self) -> blake3::Hash {
        self.digest
    }
    pub fn sampled(&self) -> blake3::Hash {
        self.sampled
    }

    /// A reader of the copy that stands, if its file is still there.
    fn standing(&self) -> Result<Option<TransferReader>, TransferError> {
        // Opened before the lock is let go, so that the copy is only ever
        // held by this transfer and by readers of it.
        let held = self.scratch.lock().map_err(|_| {
            TransferError::engine(Error::Io(io::Error::other("scratch lock poisoned")))
        })?;
        let Some(scratch) = held.as_ref() else {
            return Ok(None);
        };
        match File::open(scratch.file()) {
            Ok(file) => Ok(Some(TransferReader {
                file,
                scratch: scratch.clone(),
            })),
            Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(failed) => Err(TransferError::engine(Error::Io(failed))),
        }
    }

    /// The place of the copy that was lost, to make it again in, so that a
    /// transfer never waits on itself. The place is given up whole: whoever
    /// makes the copy again has it, and a worker that is still to unwind
    /// shares it with no other. A lost copy some reader has open is on the
    /// disk until that reader ends, and keeps its place until then.
    fn place_of_the_lost(&self) -> Option<Slot> {
        let lost = self.scratch.lock().ok()?.take()?;
        Arc::into_inner(lost).map(|lost| lost.slot)
    }

    /// The bytes, from the start. A copy whose file has gone is made again,
    /// once however many ask, and read only if it is the one that was
    /// promised.
    pub async fn reader(&self) -> Result<TransferReader, TransferError> {
        if let Some(reader) = self.standing()? {
            return Ok(reader);
        }
        let _again = self.again.lock().await;
        if let Some(reader) = self.standing()? {
            return Ok(reader);
        }
        if self.recipe.master_changed() {
            return Err(TransferError::Changed);
        }
        let slot = match self.place_of_the_lost() {
            Some(slot) => slot,
            None => self
                .pool
                .context
                .slot()
                .await
                .map_err(TransferError::engine)?,
        };
        let made = self
            .pool
            .make(self.recipe.clone(), slot)
            .await
            .map_err(TransferError::engine)?;
        if made.digest != self.digest || made.bytes != self.bytes {
            return Err(TransferError::Changed);
        }
        let scratch = Arc::new(made.scratch);
        let file = File::open(scratch.file())
            .map_err(|failed| TransferError::engine(Error::Io(failed)))?;
        *self.scratch.lock().map_err(|_| {
            TransferError::engine(Error::Io(io::Error::other("scratch lock poisoned")))
        })? = Some(scratch.clone());
        Ok(TransferReader { file, scratch })
    }
}

impl fmt::Debug for PreparedTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedTransfer")
            .field("id", &self.id)
            .field("codec", &self.codec)
            .field("bytes", &self.bytes)
            .field("digest", &self.digest)
            .field("sampled", &self.sampled)
            .finish_non_exhaustive()
    }
}

/// One reader of a prepared transfer, which holds its file.
#[derive(Debug)]
pub struct TransferReader {
    // Closed before the folder it is in can be removed.
    file: File,
    #[cfg_attr(not(test), expect(dead_code, reason = "held for the file it is of"))]
    scratch: Arc<Scratch>,
}

impl Read for TransferReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Seek for TransferReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

/// Dropping the pool drains workers before the data directory can be unlocked.
/// Async servers call `close` on a blocking thread during shutdown.
pub struct TranscodePool {
    workers: NonZeroUsize,
    context: Arc<Context>,
    _join: [JoinWorkers; 2],
}

impl fmt::Debug for TranscodePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TranscodePool")
            .field("workers", &self.workers)
            .finish_non_exhaustive()
    }
}

impl TranscodePool {
    pub fn default_workers() -> NonZeroUsize {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        NonZeroUsize::new(cores.saturating_sub(1)).unwrap_or(NonZeroUsize::MIN)
    }

    /// Threads start on demand. One pool owns all flights for the cache.
    pub fn new(
        store: Arc<ServerStore>,
        cache: TranscodeCache,
        workers: NonZeroUsize,
    ) -> Result<Self, Error> {
        let (threads, join) = Workers::new(workers.get(), "transcode");
        let (index, join_index) = Workers::new(1, "transcode cache");
        Ok(Self {
            workers,
            context: Arc::new(Context {
                workers: threads,
                index,
                store,
                cache: Arc::new(cache),
                release_error: Arc::default(),
                keys: Arc::default(),
                prepared: Arc::new(Semaphore::new(PREPARED)),
                #[cfg(test)]
                before_copy: Mutex::default(),
            }),
            _join: [join, join_index],
        })
    }

    /// Pin a published file until its response body is dropped, including on disconnect.
    pub async fn transfer(self: &Arc<Self>, key: blake3::Hash) -> Result<Option<Transfer>, Error> {
        let ctx = self.context.clone();
        let lease = self
            .context
            .index
            .run(None, Priority::Interactive, move |_| {
                let pin = Pin {
                    id: ctx.store.new_id()?,
                    owner: PinOwner::HttpTransfer,
                };
                Ok(ctx
                    .cache
                    .transfer(&ctx.store, key, pin)?
                    .map(|entry| ctx.lease(pin, entry)))
            })
            .await?;
        Ok(lease.map(|lease| Transfer {
            lease,
            _pool: self.clone(),
        }))
    }

    pub fn cache(&self) -> &TranscodeCache {
        &self.context.cache
    }

    /// Join all workers and report any deferred pin-release error.
    pub fn close(self) -> Result<(), Error> {
        let error = self.context.release_error.clone();
        drop(self);
        let mut guard = error
            .lock()
            .map_err(|_| Error::Io(io::Error::other("release error lock poisoned")))?;
        match guard.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn make(&self, recipe: Arc<Recipe>, slot: Slot) -> Result<Made, Error> {
        let context = self.context.clone();
        self.context
            .workers
            .run(None, Priority::Background, move |cancel| {
                #[cfg(test)]
                {
                    let hold = context.before_copy.lock().unwrap().take();
                    if let Some(hold) = hold {
                        hold();
                    }
                }
                recipe.make(&context.cache, slot, cancel)
            })
            .await
    }

    /// Makes one tagged copy, encoding its audio first where that is not in
    /// the cache. It waits while as many stand as may at once. Dropping this
    /// future withdraws it and leaves nothing behind.
    pub async fn prepare(
        self: &Arc<Self>,
        item: TransferItem,
    ) -> Result<PreparedTransfer, Arc<Error>> {
        let slot = self.context.slot().await?;
        self.prepare_in(slot, item).await
    }

    async fn prepare_in(
        self: &Arc<Self>,
        slot: Slot,
        item: TransferItem,
    ) -> Result<PreparedTransfer, Arc<Error>> {
        let TransferItem {
            master,
            audio,
            mut packaging,
        } = item;
        let audio = match audio {
            TransferAudio::Encode(encoding) => {
                // Gain is applied once: the player would add what is tagged
                // to what is in the audio already.
                if encoding.profile.dsp.replay_gain != ReplayGain::Off {
                    Arc::make_mut(&mut packaging).tags.replay_gain = GainTags::default();
                }
                RecipeAudio::Encode(
                    self.context
                        .encode(
                            EncodeItem {
                                master: master.clone(),
                                encoding,
                            },
                            Priority::Background,
                        )
                        .await?,
                )
            }
            TransferAudio::PassThrough(codec) => RecipeAudio::PassThrough(codec),
        };
        let recipe = Arc::new(Recipe {
            master,
            audio,
            packaging,
        });
        let made = self.make(recipe.clone(), slot).await?;
        Ok(PreparedTransfer {
            id: self.context.store.new_id()?,
            codec: recipe.source().codec(),
            bytes: made.bytes,
            digest: made.digest,
            sampled: made.sampled,
            scratch: Mutex::new(Some(Arc::new(made.scratch))),
            again: tokio::sync::Mutex::default(),
            recipe,
            pool: self.clone(),
        })
    }

    /// Makes the tagged copies of a window, in order, as many of them as may
    /// stand now and at least the first. A caller writes what it gets, lets
    /// it go and asks for the rest: one that waited for more while it held
    /// some could wait for another that did the same. For the same reason a
    /// caller that holds any is to use [`Self::prepare_ahead`].
    pub async fn prepare_window(
        self: &Arc<Self>,
        items: Vec<TransferItem>,
    ) -> Vec<Result<PreparedTransfer, Arc<Error>>> {
        let mut items = items.into_iter().take(SYNC_WINDOW);
        let mut made = Vec::new();
        if let Some(first) = items.next() {
            made.push(self.prepare(first).await);
        }
        for item in items {
            match self.prepare_ahead(item).await {
                Some(next) => made.push(next),
                None => break,
            }
        }
        made
    }

    /// Makes one tagged copy if one more may stand now, and `None` without
    /// waiting if it may not.
    pub async fn prepare_ahead(
        self: &Arc<Self>,
        item: TransferItem,
    ) -> Option<Result<PreparedTransfer, Arc<Error>>> {
        let slot = self.context.prepared.clone().try_acquire_owned().ok()?;
        Some(self.prepare_in(slot, item).await)
    }

    /// Ensures a single encode is in the cache at the given [`Priority`].
    ///
    /// Interactive requests are admitted ahead of queued background work (and
    /// promote any matching queued background flight) and spawn external
    /// encoders at the server's inherited OS priority; an encode already
    /// spawned in the background keeps its lowered OS priority if joined
    /// mid-run. Dropping this future withdraws the wait.
    pub async fn encode<'pool>(
        &'pool self,
        item: EncodeItem,
        priority: Priority,
    ) -> Result<Encoded<'pool>, Arc<Error>> {
        let lease = self.context.encode(item, priority).await?;
        Ok(Encoded {
            lease,
            _pool: std::marker::PhantomData,
        })
    }

    /// Has each encode in the cache and hands `each` what came of it as it
    /// is known, by its place in `items`. One that fails says nothing of the
    /// others. An encode is held until what `each` was handed is dropped.
    ///
    /// Jobs and disconnected callers can stop independently. Dropping this
    /// future withdraws its waits.
    pub async fn encode_batch<'pool>(
        &'pool self,
        items: Vec<EncodeItem>,
        cancel: &JobCancel,
        each: impl FnMut(usize, Result<Encoded<'pool>, Arc<Error>>),
    ) -> Result<(), Error> {
        self.encode_batch_limited(items, self.workers, cancel, each)
            .await
    }

    /// [`TranscodePool::encode_batch`], with at most `limit` of the items
    /// under way at once, and never more than the pool has workers.
    pub async fn encode_batch_limited<'pool>(
        &'pool self,
        items: Vec<EncodeItem>,
        limit: NonZeroUsize,
        cancel: &JobCancel,
        mut each: impl FnMut(usize, Result<Encoded<'pool>, Arc<Error>>),
    ) -> Result<(), Error> {
        let mut pending = stream::iter(items.into_iter().enumerate())
            .map(|(index, item)| async move {
                (index, self.context.encode(item, Priority::Background).await)
            })
            .buffer_unordered(limit.min(self.workers).get());
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            cancel.check()?;
            tokio::select! {
                _ = tick.tick() => {},
                result = pending.next() => {
                    let Some((index, result)) = result else { return Ok(()) };
                    each(index, result.map(|lease| Encoded {
                        lease,
                        _pool: std::marker::PhantomData,
                    }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
