//! Covers, designed for fast touchpad flicks: in a recorded trace, a median
//! of about 4,000 points a second, a tenth of them past 16,000 and peaks
//! near 47,000, and most of every flick the system's momentum.
//!
//! - **What is wanted** is said by the wall each frame, in order: where the
//!   flick will come to rest first (it is predicted from the momentum),
//!   then what is on screen that will stay there long enough to be seen,
//!   then the way there in the direction of travel. The look-ahead is
//!   simply the distance to the predicted rest, so it grows with speed.
//! - **Stale requests are dropped.** The loader holds the latest list
//!   only. A fetch whose cover has left the list, or is wanted at other
//!   pixels since the scale changed, is aborted, which closes its
//!   connection, and the server drops the cover from its own queue if it
//!   has not begun it. A fetched cover that is no longer wanted is kept
//!   compressed and not decoded, and read again whenever it is wanted
//!   again.
//! - **Decoding is bounded**: a few threads at most, by a semaphore, and
//!   each cover is resized there to the pixels it is drawn at.
//! - **The caches are bounded**: decoded pixels by bytes, least recently
//!   drawn first out (and out of GPUI's sprite atlas too), and the
//!   compressed bytes by bytes.
//! - **No tile is ever blank.** Every cover decoded leaves its average
//!   colour behind, kept for good (16 bytes a record), so a tile shows its
//!   own colour once its cover has been seen, and a colour from its name
//!   before that.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{App, RenderImage, Rgba};
use ritornel_contract::{Id, LibraryChange, LibraryEvent};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::net::{ArtHttp, Net, NoArt};

/// Fetches at once. The server renders a cover on its own threads, newest
/// first, when its size is not cached on disk yet.
const MAX_FETCHES: usize = 8;
/// Compressed covers kept: about 1,000 at 384 pixels.
const COMPRESSED_BUDGET: usize = 32 * 1024 * 1024;
/// A cover that arrives while its tile is on screen comes up over this.
pub(crate) const FADE: Duration = crate::theme::motion::dur(crate::theme::motion::FAST_MS);

/// Whether an event says the artwork of an album or artist changed. What
/// the server had no picture for before, it may have one for now.
pub(crate) fn have_changed(event: &LibraryEvent) -> bool {
    event.changed.contains(&LibraryChange::Artwork)
}

/// What the wall wants, most wanted first, and the pixels it draws them at.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Wants {
    pub missing_epoch: u64,
    pub ids: Vec<Id>,
    /// The regular grid may have a cached cover even when a smaller size is unavailable.
    pub grid_px: u32,
    pub px: u32,
}

/// A cover decoded, or one that is not there.
pub(crate) enum Arrived {
    Ready {
        art: Id,
        px: u32,
        image: Arc<RenderImage>,
        color: Rgba,
        bytes: usize,
    },
    Missing {
        art: Id,
        px: u32,
        epoch: u64,
    },
}

/// Counts for the measure.
#[derive(Default, Clone, Copy, Debug)]
pub(crate) struct LoaderCounts {
    pub fetched: u64,
    pub aborted: u64,
    pub decoded: u64,
    pub skipped_decode: u64,
}

pub(crate) fn decoders() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |count| count.get());
    cores.saturating_sub(2).clamp(2, 4)
}

/// Shared concurrency limit for cover decoding and blurring across the wall and
/// every view, so bursts of covers do not spawn dozens of blocking threads or
/// hold dozens of full-size decode buffers in memory at once.
fn decode_semaphore() -> Arc<Semaphore> {
    static DECODE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(DECODE.get_or_init(|| Arc::new(Semaphore::new(decoders()))))
}

/// Runs participating cover decoding or blurring on the blocking pool under
/// the shared concurrency limit. The owned permit moves into the blocking
/// closure so aborting the async waiter cannot release a permit while the
/// blocking thread is still running.
pub(crate) async fn decode<T, F>(work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    decode_with(decode_semaphore(), work).await
}

async fn decode_with<T, F>(sem: Arc<Semaphore>, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> Option<T> + Send + 'static,
{
    let permit = sem.acquire_owned().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .ok()
    .flatten()
}

/// Abort handles for in-flight page art tasks; dropping the bag aborts every
/// task still queued or running so closed pages do not stall later views.
#[derive(Default)]
pub(crate) struct FetchBag(Vec<tokio::task::AbortHandle>);

impl FetchBag {
    pub(crate) fn push(&mut self, handle: tokio::task::AbortHandle) {
        self.0.retain(|existing| !existing.is_finished());
        self.0.push(handle);
    }

    pub(crate) fn clear(&mut self) {
        for handle in self.0.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for FetchBag {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A Tokio task handle that aborts its task when dropped, so replacing or
/// cancelling a GPUI future does not leave background HTTP or decode work
/// running detached.
pub(crate) struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> AbortOnDrop<T> {
    pub(crate) fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self(handle)
    }
}

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How a fetch for the wall ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// The decoded cover was sent to the wall.
    Delivered,
    /// No usable cover in the catalog that was asked.
    Missing(u64),
    /// It was read, but the wall had moved on before it was decoded: it is
    /// kept compressed, and asked for again whenever it is wanted again.
    Dropped,
    /// It could not be read this time.
    Failed,
}

/// What the loader holds back: covers sent while the wall still names
/// them, and covers that could not be read.
#[derive(Default)]
struct Held {
    /// Sent at these pixels: until the wall takes one in, its list still
    /// names it.
    delivered: HashMap<(Id, u32), Read>,
    retries: Retries,
}

impl Held {
    /// A fetch of `art` at `px` ended.
    fn ended(&mut self, art: Id, px: u32, read: Read, now: Instant) {
        match read {
            Read::Delivered | Read::Missing(_) => {
                self.retries.read(art);
                self.delivered.insert((art, px), read);
            }
            Read::Dropped => self.retries.read(art),
            Read::Failed => {
                self.retries.failed(art, now);
            }
        }
    }

    /// Lets go of what the wall no longer names at the pixels it draws at:
    /// it has taken those in, or moved on, and wanted again they are read
    /// again.
    fn settle(&mut self, wants: &Wants, wanted: &HashSet<Id>) {
        self.delivered.retain(|(art, px), read| {
            *px == wants.px
                && wanted.contains(art)
                && !matches!(read, Read::Missing(epoch) if *epoch != wants.missing_epoch)
        });
    }

    /// Whether `art` is not to be asked for at `px` yet.
    fn holds(&self, art: Id, px: u32, now: Instant) -> bool {
        self.delivered.contains_key(&(art, px)) || self.retries.waits(art, now)
    }

    /// When the first of `wants` that could not be read may be asked for
    /// again: the wall says nothing new while it rests, so the loader wakes
    /// itself then.
    fn wake(&self, wants: &Wants, now: Instant) -> Option<Instant> {
        self.retries.next(&wants.ids, now)
    }
}

/// The first wait before a cover that could not be read is asked for again.
/// Each failure after doubles it, up to `RETRY_MOST`, so one the server keeps
/// failing is asked for now and then, and not at every frame.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_MOST: Duration = Duration::from_secs(64);

/// The covers that could not be read, and when each may be asked for again.
#[derive(Default)]
pub(crate) struct Retries(HashMap<Id, (Instant, u32)>);

impl Retries {
    /// `art` could not be read at `now`: how long until it may be asked
    /// for again.
    pub(crate) fn failed(&mut self, art: Id, now: Instant) -> Duration {
        let failures = self.0.get(&art).map_or(0, |(_, failures)| *failures);
        let wait = RETRY_FIRST
            .saturating_mul(1 << failures.min(6))
            .min(RETRY_MOST);
        self.0.insert(art, (now + wait, failures + 1));
        wait
    }

    /// `art` was read, or it is not there: no more waiting for it.
    pub(crate) fn read(&mut self, art: Id) {
        self.0.remove(&art);
    }

    /// Whether `art` is not to be asked for yet.
    pub(crate) fn waits(&self, art: Id, now: Instant) -> bool {
        self.0.get(&art).is_some_and(|(again, _)| *again > now)
    }

    /// When the first of `wanted` still waiting may be asked for again.
    fn next(&self, wanted: &[Id], now: Instant) -> Option<Instant> {
        wanted
            .iter()
            .filter_map(|art| self.0.get(art))
            .map(|(again, _)| *again)
            .filter(|again| *again > now)
            .min()
    }
}

/// Draws the entity again after `wait`, for what it waits to ask for again
/// (`Retries`).
pub(crate) fn notify_after<T: 'static>(wait: Duration, cx: &mut gpui::Context<T>) {
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(wait).await;
        this.update(cx, |_, cx| cx.notify()).ok();
    })
    .detach();
}

/// Sleeps until `at`; with none, for ever.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// Starts the loader on the network runtime. It runs until `wants` is dropped.
pub(crate) fn start(
    net: Arc<Net>,
) -> (
    watch::Sender<Arc<Wants>>,
    UnboundedReceiver<Arrived>,
    Arc<std::sync::Mutex<LoaderCounts>>,
) {
    let (wants, wanted) = watch::channel(Arc::new(Wants::default()));
    let (arrive, arrived) = unbounded();
    let counts = Arc::new(std::sync::Mutex::new(LoaderCounts::default()));
    let loader = Loader {
        art: Arc::clone(&net.art),
        sizes: net.image_sizes.clone(),
        wanted,
        arrive,
        decode: decode_semaphore(),
        compressed: Arc::new(std::sync::Mutex::new(Compressed::default())),
        counts: Arc::clone(&counts),
    };
    net.rt().spawn(loader.run());
    (wants, arrived, counts)
}

struct Loader {
    art: Arc<ArtHttp>,
    sizes: Vec<u32>,
    wanted: watch::Receiver<Arc<Wants>>,
    arrive: UnboundedSender<Arrived>,
    decode: Arc<Semaphore>,
    compressed: Arc<std::sync::Mutex<Compressed>>,
    counts: Arc<std::sync::Mutex<LoaderCounts>>,
}

#[derive(Default)]
struct Compressed {
    map: HashMap<(Id, u32), Arc<Vec<u8>>>,
    order: VecDeque<(Id, u32)>,
    bytes: usize,
}

impl Compressed {
    fn get(&self, key: (Id, u32)) -> Option<Arc<Vec<u8>>> {
        self.map.get(&key).cloned()
    }

    fn put(&mut self, key: (Id, u32), bytes: Arc<Vec<u8>>) {
        if self.map.contains_key(&key) {
            return;
        }
        self.bytes += bytes.len();
        self.map.insert(key, bytes);
        self.order.push_back(key);
        while self.bytes > COMPRESSED_BUDGET {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(gone) = self.map.remove(&old) {
                self.bytes -= gone.len();
            }
        }
    }

    fn discard_unreadable(&mut self, key: (Id, u32), bytes: &Arc<Vec<u8>>) {
        // An aborted fetch can finish decoding after another fetch has replaced its bytes.
        if self
            .map
            .get(&key)
            .is_some_and(|held| Arc::ptr_eq(held, bytes))
        {
            self.map.remove(&key);
            self.bytes -= bytes.len();
            self.order.retain(|entry| *entry != key);
        }
    }
}

impl Loader {
    async fn run(mut self) {
        let mut tasks: JoinSet<(Id, u32, Read)> = JoinSet::new();
        // Each cover fetched, for the pixels it was asked at.
        let mut running: HashMap<Id, (u32, tokio::task::AbortHandle)> = HashMap::new();
        let mut held = Held::default();
        loop {
            let wants = Arc::clone(&self.wanted.borrow_and_update());
            let wanted: HashSet<Id> = wants.ids.iter().copied().collect();
            // Stale: no longer wanted, or wanted at other pixels.
            running.retain(|art, (px, handle)| {
                let keep = *px == wants.px && wanted.contains(art);
                if !keep {
                    handle.abort();
                    if let Ok(mut counts) = self.counts.lock() {
                        counts.aborted += 1;
                    }
                }
                keep
            });
            let now = Instant::now();
            held.settle(&wants, &wanted);
            for art in &wants.ids {
                if running.len() >= MAX_FETCHES {
                    break;
                }
                if running.contains_key(art) || held.holds(*art, wants.px, now) {
                    continue;
                }
                let handle = tasks.spawn(self.fetch(*art, wants.px));
                running.insert(*art, (wants.px, handle));
            }
            let again = held.wake(&wants, now);
            tokio::select! {
                changed = self.wanted.changed() => {
                    if changed.is_err() {
                        tasks.abort_all();
                        return;
                    }
                }
                Some(done) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    // One aborted after it ended, for a cover asked for
                    // again since, says nothing of the fetch now running.
                    if let Ok((id, (art, px, read))) = done
                        && running.get(&art).is_some_and(|(_, handle)| handle.id() == id)
                    {
                        running.remove(&art);
                        held.ended(art, px, read, Instant::now());
                    }
                }
                () = sleep_until(again), if again.is_some() => {}
            }
        }
    }

    fn fetch(&self, art: Id, px: u32) -> impl Future<Output = (Id, u32, Read)> + Send + 'static {
        let http = Arc::clone(&self.art);
        let sizes = self.sizes.clone();
        let decode = Arc::clone(&self.decode);
        let compressed = Arc::clone(&self.compressed);
        let arrive = self.arrive.clone();
        let wanted = self.wanted.clone();
        let epoch = wanted.borrow().missing_epoch;
        let grid_px = wanted.borrow().grid_px;
        let still_wanted = wanted.clone();
        let counts = Arc::clone(&self.counts);
        // Whether the wall still wants it, at these pixels.
        let still = move || {
            let wants = still_wanted.borrow();
            wants.px == px && wants.ids.contains(&art)
        };
        async move {
            let missing = || {
                let _ = arrive.unbounded_send(Arrived::Missing { art, px, epoch });
                (art, px, Read::Missing(epoch))
            };
            let bucket = crate::net::bucket_in(&sizes, px);
            let fetch_bucket = |size| {
                let http = Arc::clone(&http);
                let compressed = Arc::clone(&compressed);
                let counts = Arc::clone(&counts);
                async move {
                    let key = (art, size);
                    if let Some(bytes) = compressed.lock().ok().and_then(|held| held.get(key)) {
                        return Ok(bytes);
                    }
                    let bytes = Arc::new(http.get(art, size).await?);
                    if let Ok(mut held) = compressed.lock() {
                        held.put(key, Arc::clone(&bytes));
                    }
                    if let Ok(mut counts) = counts.lock() {
                        counts.fetched += 1;
                    }
                    Ok(bytes)
                }
            };
            // A disconnected source may leave only the regular grid size on disk.
            // Reuse it in memory first, or ask once for it after a smaller size misses.
            let grid = crate::net::bucket_in(&sizes, grid_px);
            let result = if grid > bucket
                && let Some(bytes) = compressed
                    .lock()
                    .ok()
                    .and_then(|held| held.get((art, grid)))
            {
                Ok((grid, bytes))
            } else {
                match fetch_bucket(bucket).await {
                    Err(NoArt::Missing) if grid > bucket => {
                        if !still() {
                            return (art, px, Read::Dropped);
                        }
                        fetch_bucket(grid).await.map(|bytes| (grid, bytes))
                    }
                    answer => answer.map(|bytes| (bucket, bytes)),
                }
            };
            let (size, bytes) = match result {
                Ok(pair) => pair,
                Err(NoArt::Missing) => return missing(),
                // Asked for again after a while (`Retries`).
                Err(NoArt::Failed) => return (art, px, Read::Failed),
            };
            // Not square, and too short once cut square: once more, larger.
            let (size, bytes) = if size == bucket
                && let Some(larger) = sharper(&bytes, px, bucket, &sizes)
                && still()
                && let Ok(sharp) = fetch_bucket(larger).await
            {
                (larger, sharp)
            } else {
                (size, bytes)
            };
            let Ok(permit) = Arc::clone(&decode).acquire_owned().await else {
                return (art, px, Read::Dropped);
            };
            // Waiting for a decoder, the wall may have moved on.
            if !still() {
                if let Ok(mut counts) = counts.lock() {
                    counts.skipped_decode += 1;
                }
                return (art, px, Read::Dropped);
            }
            let decoded = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let image = decode_cover(&bytes, px);
                if image.is_none()
                    && let Ok(mut held) = compressed.lock()
                {
                    held.discard_unreadable((art, size), &bytes);
                }
                image
            })
            .await
            .ok()
            .flatten();
            // A scale change may have landed while decoding on the blocking pool.
            if wanted.borrow().px != px {
                return (art, px, Read::Dropped);
            }
            match decoded {
                Some((image, color, size)) => {
                    if let Ok(mut counts) = counts.lock() {
                        counts.decoded += 1;
                    }
                    let _ = arrive.unbounded_send(Arrived::Ready {
                        art,
                        px,
                        image: Arc::new(image),
                        color,
                        bytes: size,
                    });
                }
                None => return missing(),
            }
            (art, px, Read::Delivered)
        }
    }
}

/// Images evicted or released while another borrower (a flying cover, an
/// ebbing wash in `Shell`, a lifted search thumbnail, or `frost::LAST`) still
/// held a clone, waiting until only this queue holds the last reference.
#[derive(Default)]
struct PendingDrops {
    images: Vec<Arc<RenderImage>>,
}

/// Removes and returns images from `images` whose last remaining strong
/// reference lives in `images`, so they can be dropped from the sprite atlas
/// without disturbing clones still borrowed elsewhere.
pub(crate) fn take_unshared(images: &mut Vec<Arc<RenderImage>>) -> Vec<Arc<RenderImage>> {
    let mut ready = Vec::new();
    let mut i = 0;
    while i < images.len() {
        let unshared = images
            .get(i)
            .is_some_and(|image| Arc::strong_count(image) == 1);
        if unshared {
            ready.push(images.swap_remove(i));
        } else {
            i += 1;
        }
    }
    ready
}

impl PendingDrops {
    fn push(&mut self, image: Arc<RenderImage>) {
        if !self.images.iter().any(|held| Arc::ptr_eq(held, &image)) {
            self.images.push(image);
        }
    }

    fn take_unshared(&mut self) -> Vec<Arc<RenderImage>> {
        take_unshared(&mut self.images)
    }
}

thread_local! {
    static PENDING_DROPS: std::cell::RefCell<PendingDrops> = Default::default();
}

/// Drops `image` from every window's sprite atlas when nothing else still
/// holds a clone, or queues it for `flush_dropped` once the last external
/// borrower lets go so it is never stranded in the atlas.
pub(crate) fn drop_unshared(
    image: Arc<RenderImage>,
    window: Option<&mut gpui::Window>,
    cx: &mut App,
) {
    // The soft-colour cache lets go of its own pictures (`theme::flush_soft`);
    // held here too, neither would ever hold the last copy.
    if crate::theme::soft_holds(&image) {
        return;
    }
    if Arc::strong_count(&image) == 1 {
        match window {
            Some(window) => cx.drop_image(image, Some(window)),
            // GPUI cannot reach the window being updated, whose atlas would
            // keep the picture for good: dropped once that update is over.
            None => cx.defer(move |cx| cx.drop_image(image, None)),
        }
    } else {
        PENDING_DROPS.with(|pending| pending.borrow_mut().push(image));
    }
}

/// How many pictures wait for their last borrower to let go before they
/// leave the sprite atlas, for the script's `held` step.
#[cfg(any(test, feature = "dev-tools"))]
pub(crate) fn waiting_drops() -> usize {
    PENDING_DROPS.with(|pending| pending.borrow().images.len())
}

/// Drops any queued view images whose external borrowers have released them.
pub(crate) fn flush_dropped(window: &mut gpui::Window, cx: &mut App) {
    let ready = PENDING_DROPS.with(|pending| {
        let mut queue = pending.borrow_mut();
        if queue.images.is_empty() {
            return Vec::new();
        }
        queue.take_unshared()
    });
    if ready.is_empty() {
        return;
    }
    for image in ready {
        cx.drop_image(image, Some(window));
    }
    crate::platform::give_back();
}

/// Decodes a JPEG whole, keeping its shape, as RGBA: an artist's portrait,
/// which the banner crops and melts itself (`banner::melted`).
pub(crate) fn decode_picture(jpeg: &[u8]) -> Option<image::RgbaImage> {
    Some(
        image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
            .ok()?
            .into_rgba8(),
    )
}

/// Keep both dimensions and hand GPUI the pixels in BGRA order.
fn decode_scan(jpeg: &[u8]) -> Option<(RenderImage, usize)> {
    let mut pixels = decode_picture(jpeg)?;
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let bytes = pixels.len();
    Some((RenderImage::new(vec![image::Frame::new(pixels)]), bytes))
}

/// A picture cut square as `object-fit: cover` shows it in a square: at the
/// middle across, and `down` of the way down (0.3 for `center 30%`, as the
/// artist's banner cuts their portrait, so that a tall portrait keeps its
/// face in the wall's circle; 0.5 for the middle).
pub(crate) fn squared(image: image::DynamicImage, down: f32) -> image::DynamicImage {
    let (w, h) = (image.width(), image.height());
    if w > h {
        image.crop_imm((w - h) / 2, 0, h, h)
    } else if h > w {
        image.crop_imm(0, ((h - w) as f32 * down).round() as u32, w, w)
    } else {
        image
    }
}

/// Where a picture is cut square for its tile (`squared`).
pub(crate) const TILE_DOWN: f32 = 0.3;

/// The size to ask for again when a picture fetched at `bucket`, `jpeg`, is
/// not square and so too short once cut square for a slot `px` pixels: the
/// server sizes a picture by its longer side. `None` when it is square, when
/// it is sharp enough already, or when the server sent it smaller than it
/// asked, so it has no larger one.
pub(crate) fn sharper(jpeg: &[u8], px: u32, bucket: u32, sizes: &[u32]) -> Option<u32> {
    let (w, h) =
        image::ImageReader::with_format(std::io::Cursor::new(jpeg), image::ImageFormat::Jpeg)
            .into_dimensions()
            .ok()?;
    let (short, long) = (w.min(h).max(1), w.max(h));
    if short >= px || long < bucket {
        return None;
    }
    let wanted = (u64::from(px) * u64::from(long)).div_ceil(u64::from(short));
    let wanted = u32::try_from(wanted).unwrap_or(u32::MAX);
    let next = crate::net::bucket_in(sizes, wanted);
    (next > bucket).then_some(next)
}

/// A picture for a square slot `px` pixels: fetched at the size the slot
/// asks for, and once more at a larger one when it is not square and so too
/// short once cut square (`sharper`); then decoded (`decode_cover`). One
/// that cannot be decoded is as good as missing.
pub(crate) async fn fetch_square(
    http: &crate::net::ArtHttp,
    sizes: &[u32],
    art: Id,
    px: u32,
) -> Result<(RenderImage, Rgba, usize), NoArt> {
    let bucket = crate::net::bucket_in(sizes, px);
    let mut bytes = http.get(art, bucket).await?;
    if let Some(larger) = sharper(&bytes, px, bucket, sizes)
        && let Ok(again) = http.get(art, larger).await
    {
        bytes = again;
    }
    decode(move || decode_cover(&bytes, px))
        .await
        .ok_or(NoArt::Missing)
}

/// Decodes a JPEG, cuts it square as it is shown (`squared`), resizes it
/// to `px` square when it is larger, swaps it to BGRA for GPUI and reads its
/// average colour.
pub(crate) fn decode_cover(jpeg: &[u8], px: u32) -> Option<(RenderImage, Rgba, usize)> {
    let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok()?;
    // A picture larger than `px` either way is made `px` square, as it was
    // before it was cut, so that a thin one is not left a few pixels wide.
    let larger = decoded.width() > px || decoded.height() > px;
    let decoded = squared(decoded, TILE_DOWN);
    let decoded = if larger {
        decoded.resize_exact(px, px, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let mut pixels = decoded.into_rgba8();
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for (at, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        if at % 7 == 0 {
            r += u64::from(px[0]);
            g += u64::from(px[1]);
            b += u64::from(px[2]);
            n += 1;
        }
        px.swap(0, 2);
    }
    let n = n.max(1) as f32 * 255.;
    let color = Rgba {
        r: r as f32 / n,
        g: g as f32 / n,
        b: b as f32 / n,
        a: 1.,
    };
    let bytes = pixels.len();
    Some((
        RenderImage::new(vec![image::Frame::new(pixels)]),
        color,
        bytes,
    ))
}

/// The covers the wall holds, decoded.
pub(crate) struct Cache {
    ready: HashMap<Id, Ready>,
    /// Each cover's average colour, once it has been seen.
    pub colors: HashMap<Id, Rgba>,
    pub missing: HashSet<(Id, u32)>,
    pub missing_epoch: u64,
    bytes: usize,
    budget: usize,
    pub evicted: u64,
}

pub(crate) struct Ready {
    pub image: Arc<RenderImage>,
    pub px: u32,
    /// When it arrived, and whether it arrived on screen and so fades in.
    pub arrived: Instant,
    pub fades: bool,
    bytes: usize,
    used: u64,
}

impl Cache {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            ready: HashMap::new(),
            colors: HashMap::new(),
            missing: HashSet::new(),
            missing_epoch: 0,
            bytes: 0,
            budget,
            evicted: 0,
        }
    }

    /// A fresh catalog or hub can answer differently, including for requests still in flight.
    pub(crate) fn retry_missing(&mut self) {
        self.missing.clear();
        self.missing_epoch += 1;
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn len(&self) -> usize {
        self.ready.len()
    }

    /// The cover at `px`, marked as drawn in `frame`.
    pub(crate) fn get(&mut self, art: Id, px: u32, frame: u64) -> Option<&Ready> {
        let ready = self.ready.get_mut(&art)?;
        if ready.px != px {
            return None;
        }
        ready.used = frame;
        Some(ready)
    }

    /// The cover held for `art`, at whatever size.
    pub(crate) fn image(&self, art: Id) -> Option<Arc<RenderImage>> {
        self.ready.get(&art).map(|ready| Arc::clone(&ready.image))
    }

    /// Marks `art` at `px` as recently wanted so eviction prefers covers outside
    /// the current plan, returning whether it is already held at `px`.
    pub(crate) fn touch(&mut self, art: Id, px: u32, frame: u64) -> bool {
        let Some(ready) = self.ready.get_mut(&art) else {
            return false;
        };
        if ready.px != px {
            return false;
        }
        ready.used = frame;
        true
    }

    /// Takes a cover in. `expected_px`, when nonzero, is the size the wall
    /// currently draws at so a stale-scale completion cannot displace a sharp
    /// cover. `on_screen` says whether its tile is in view now.
    pub(crate) fn land(
        &mut self,
        arrived: Arrived,
        expected_px: u32,
        on_screen: impl Fn(Id) -> bool,
        frame: u64,
        cx: &mut App,
    ) {
        match arrived {
            Arrived::Missing { art, px, epoch } => {
                if epoch == self.missing_epoch {
                    self.missing.insert((art, px));
                }
            }
            Arrived::Ready {
                art,
                px,
                image,
                color,
                bytes,
            } => {
                self.colors.insert(art, color);
                if expected_px > 0 && px != expected_px {
                    drop_unshared(image, None, cx);
                    return;
                }
                if let Some(old) = self.ready.remove(&art) {
                    self.bytes -= old.bytes;
                    drop_unshared(old.image, None, cx);
                }
                self.bytes += bytes;
                self.ready.insert(
                    art,
                    Ready {
                        image,
                        px,
                        arrived: Instant::now(),
                        fades: on_screen(art),
                        bytes,
                        used: frame,
                    },
                );
                self.evict(frame, cx);
            }
        }
    }

    /// At rest, keeps little more than what is on screen and near it.
    pub(crate) fn trim(
        &mut self,
        frame: u64,
        keep: usize,
        window: &mut gpui::Window,
        cx: &mut App,
    ) {
        let before = self.bytes;
        if before > keep {
            // Inside a window's update, GPUI only drops the image from that
            // window's atlas if it is handed the window.
            self.shrink(frame, keep, Some(window), cx);
        }
        // What is wanted may stay over `keep`, with nothing to give back.
        if self.bytes < before {
            crate::platform::give_back();
            crate::debug(format_args!(
                "trim: {} MB to {} MB",
                before >> 20,
                self.bytes >> 20
            ));
        }
    }

    /// Lets the least recently drawn go, never one drawn in the last two frames.
    fn evict(&mut self, frame: u64, cx: &mut App) {
        if self.bytes > self.budget {
            self.shrink(frame, self.budget * 9 / 10, None, cx);
        }
    }

    fn shrink(
        &mut self,
        frame: u64,
        to: usize,
        mut window: Option<&mut gpui::Window>,
        cx: &mut App,
    ) {
        let mut old: Vec<(u64, Id)> = self
            .ready
            .iter()
            .filter(|(_, ready)| ready.used + 2 < frame)
            .map(|(art, ready)| (ready.used, *art))
            .collect();
        old.sort_unstable_by_key(|(used, _)| *used);
        for (_, art) in old {
            if self.bytes <= to {
                break;
            }
            if let Some(gone) = self.ready.remove(&art) {
                self.bytes -= gone.bytes;
                self.evicted += 1;
                drop_unshared(gone.image, window.as_deref_mut(), cx);
            }
        }
    }

    /// Drops every decoded cover held by the wall, deferring any still
    /// borrowed by a transition, drag chip, or page until its borrower drops it.
    pub(crate) fn drain(&mut self, mut window: Option<&mut gpui::Window>, cx: &mut App) {
        if self.ready.is_empty() {
            return;
        }
        self.bytes = 0;
        for (_, gone) in self.ready.drain() {
            drop_unshared(gone.image, window.as_deref_mut(), cx);
        }
        crate::platform::give_back();
    }
}

struct CachedImage {
    arrived: Instant,
    image: Arc<RenderImage>,
    bytes: usize,
    used: u64,
}

/// Outcome of landing a completed fetch into [`ImageCache`].
#[derive(Default)]
pub(crate) struct Landed {
    pub(crate) evicted: Vec<Arc<RenderImage>>,
    pub(crate) retry_after: Option<Duration>,
    pub(crate) notify: bool,
}

#[derive(Default)]
enum Bound {
    #[default]
    None,
    /// Tick-LRU keeping up to `max` entries, never evicting protected arts.
    LruCount(usize),
    /// When entries exceed `max`, drops every entry outside `protected` in one pass.
    PruneUnprotected(usize),
    /// Frame-LRU keeping decoded bytes within `max`, never evicting protected
    /// arts or entries drawn within the last `guard` frames.
    Bytes { max: usize, guard: u64 },
}

/// Shared on-demand picture cache with per-request in-flight tokens,
/// backoff or immediate retry, DPI-variant cleanup, protected-set retention,
/// and explicit eviction bounds.
#[derive(Default)]
pub(crate) struct ImageCache {
    entries: HashMap<(Id, u32), CachedImage>,
    bytes: usize,
    in_flight: HashMap<(Id, u32), u64>,
    missing: HashSet<(Id, u32)>,
    /// The last fetch that began before what was missing was forgotten. That it
    /// finds nothing is not remembered either.
    forgot_at: u64,
    retries: Retries,
    fetches: FetchBag,
    next_token: u64,
    clock: u64,
    protected: HashSet<Id>,
    sizes: Vec<u32>,
    bound: Bound,
    immediate_retry: bool,
    reject_unkept: bool,
    uncropped: bool,
}

impl ImageCache {
    /// Headers and chooser tiles keep the entire picture, even when it is not square.
    pub(crate) fn scans() -> Self {
        Self {
            uncropped: true,
            ..Self::default()
        }
    }

    /// Entry-count bounded tick-LRU cache with backoff retries.
    pub(crate) fn lru_count(max_entries: usize) -> Self {
        Self {
            bound: Bound::LruCount(max_entries),
            ..Self::default()
        }
    }

    /// Cache that drops all unprotected entries in one pass once count exceeds `max_entries`.
    pub(crate) fn prune_over(max_entries: usize) -> Self {
        Self {
            bound: Bound::PruneUnprotected(max_entries),
            ..Self::default()
        }
    }

    /// Byte-budget bounded frame-LRU cache protecting recently drawn frames.
    pub(crate) fn by_bytes(max: usize, guard: u64) -> Self {
        Self {
            bound: Bound::Bytes { max, guard },
            ..Self::default()
        }
    }

    /// Retries failures immediately on the next request instead of backing off.
    pub(crate) fn immediate_retry(mut self) -> Self {
        self.immediate_retry = true;
        self
    }

    /// Drops late completions whose art ID is no longer in the protected set.
    pub(crate) fn reject_unkept(mut self) -> Self {
        self.reject_unkept = true;
        self
    }

    pub(crate) fn begin_frame(&mut self) {
        self.clock = self.clock.wrapping_add(1);
    }

    /// Sets the active pixel sizes for DPI-aware views, dropping stale-size
    /// in-flight keys while keeping older cached sizes as fallbacks.
    pub(crate) fn set_sizes(&mut self, sizes: &[u32]) {
        if self.sizes.as_slice() != sizes {
            self.sizes.clear();
            self.sizes.extend_from_slice(sizes);
            self.in_flight
                .retain(|&(_, px), _| self.sizes.contains(&px));
        }
    }

    pub(crate) fn clear_protected(&mut self) {
        self.protected.clear();
    }

    pub(crate) fn protect(&mut self, art: Id) {
        self.protected.insert(art);
    }

    pub(crate) fn set_protected(&mut self, keep: HashSet<Id>, cx: &mut App) {
        self.protected = keep;
        let mut evicted = Vec::new();
        self.evict_excess(&mut evicted);
        for old in evicted {
            drop_unshared(old, None, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_protected_raw(&mut self, keep: HashSet<Id>) -> Vec<Arc<RenderImage>> {
        self.protected = keep;
        let mut evicted = Vec::new();
        self.evict_excess(&mut evicted);
        evicted
    }

    pub(crate) fn is_protected(&self, art: Id) -> bool {
        self.protected.contains(&art)
    }

    pub(crate) fn get(&mut self, art: Id, px: u32) -> Option<Arc<RenderImage>> {
        if matches!(self.bound, Bound::LruCount(_)) {
            self.clock = self.clock.wrapping_add(1);
        }
        let entry = self.entries.get_mut(&(art, px))?;
        entry.used = self.clock;
        Some(Arc::clone(&entry.image))
    }

    pub(crate) fn peek(&self, art: Id, px: u32) -> Option<Arc<RenderImage>> {
        self.entries
            .get(&(art, px))
            .map(|entry| Arc::clone(&entry.image))
    }

    pub(crate) fn arrived(&self, art: Id, px: u32) -> Option<Instant> {
        self.entries.get(&(art, px)).map(|entry| entry.arrived)
    }

    /// Returns the largest cached variant of `art` at any pixel size.
    pub(crate) fn get_any(&self, art: Id) -> Option<Arc<RenderImage>> {
        self.entries
            .iter()
            .filter(|((id, _), _)| *id == art)
            .max_by_key(|((_, px), _)| *px)
            .map(|(_, entry)| Arc::clone(&entry.image))
    }

    pub(crate) fn contains(&self, art: Id, px: u32) -> bool {
        self.entries.contains_key(&(art, px))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(crate) fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Marks `(art, px)` as in-flight if it should be fetched now, returning a
    /// unique per-request token for completion checks.
    pub(crate) fn want(&mut self, art: Id, px: u32, now: Instant) -> Option<u64> {
        if self.entries.contains_key(&(art, px))
            || self.missing.contains(&(art, px))
            || self.retries.waits(art, now)
            || self.in_flight.contains_key(&(art, px))
        {
            return None;
        }
        self.next_token = self.next_token.wrapping_add(1);
        let token = self.next_token;
        self.in_flight.insert((art, px), token);
        Some(token)
    }

    /// Applies a fetch outcome, updating cache/retry state and returning any
    /// evicted images for atlas cleanup.
    pub(crate) fn land(
        &mut self,
        art: Id,
        px: u32,
        token: u64,
        result: Result<(Arc<RenderImage>, usize), NoArt>,
        now: Instant,
    ) -> Landed {
        let mut out = Landed::default();
        if self.in_flight.get(&(art, px)).copied() != Some(token) {
            return out;
        }
        self.in_flight.remove(&(art, px));
        match result {
            Ok((image, bytes)) => {
                self.retries.read(art);
                if self.reject_unkept && !self.protected.contains(&art) {
                    out.evicted.push(image);
                    return out;
                }
                self.insert(art, px, image, bytes, now, &mut out.evicted);
                out.notify = true;
            }
            Err(NoArt::Missing) if !self.immediate_retry => {
                self.retries.read(art);
                if token > self.forgot_at {
                    self.missing.insert((art, px));
                } else {
                    out.notify = true;
                }
            }
            Err(NoArt::Failed) if !self.immediate_retry => {
                if !self.retries.waits(art, now) {
                    out.retry_after = Some(self.retries.failed(art, now));
                }
            }
            Err(_) => {}
        }
        out
    }

    fn remove_entry(&mut self, key: (Id, u32), evicted: &mut Vec<Arc<RenderImage>>) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            evicted.push(old.image);
        }
    }

    fn insert(
        &mut self,
        art: Id,
        px: u32,
        image: Arc<RenderImage>,
        bytes: usize,
        mut arrived: Instant,
        evicted: &mut Vec<Arc<RenderImage>>,
    ) {
        if !self.sizes.is_empty() {
            let stale: Vec<(Id, u32)> = self
                .entries
                .keys()
                .copied()
                .filter(|&(id, size)| id == art && size != px && !self.sizes.contains(&size))
                .collect();
            for key in stale {
                // A sharper copy replaces the fallback without another fade.
                if let Some(entry) = self.entries.get(&key) {
                    arrived = arrived.min(entry.arrived);
                }
                self.remove_entry(key, evicted);
            }
        }
        if matches!(self.bound, Bound::LruCount(_)) {
            self.clock = self.clock.wrapping_add(1);
        }
        let entry = CachedImage {
            arrived,
            image,
            bytes,
            used: self.clock,
        };
        if let Some(old) = self.entries.insert((art, px), entry) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            evicted.push(old.image);
        }
        self.bytes += bytes;
        self.evict_excess(evicted);
    }

    fn evict_excess(&mut self, evicted: &mut Vec<Arc<RenderImage>>) {
        let (over, guard) = match self.bound {
            Bound::None => (false, 0),
            Bound::PruneUnprotected(max) => {
                if self.entries.len() > max {
                    let keys: Vec<(Id, u32)> = self
                        .entries
                        .keys()
                        .copied()
                        .filter(|(id, _)| !self.protected.contains(id))
                        .collect();
                    for key in keys {
                        self.remove_entry(key, evicted);
                    }
                }
                return;
            }
            Bound::LruCount(max) => (self.entries.len() > max, 0),
            Bound::Bytes { max, guard } => (self.bytes > max, guard),
        };
        if !over {
            return;
        }
        let mut victims: Vec<(u64, (Id, u32))> = self
            .entries
            .iter()
            .filter(|((id, _), entry)| {
                !self.protected.contains(id)
                    && (guard == 0 || entry.used.saturating_add(guard) < self.clock)
            })
            .map(|(&key, entry)| (entry.used, key))
            .collect();
        victims.sort_unstable_by_key(|&(used, _)| used);
        for (_, key) in victims {
            let done = match self.bound {
                Bound::LruCount(max) => self.entries.len() <= max,
                Bound::Bytes { max, .. } => self.bytes <= max,
                Bound::None | Bound::PruneUnprotected(_) => true,
            };
            if done {
                break;
            }
            self.remove_entry(key, evicted);
        }
    }

    /// Cancels all in-flight fetches without dropping cached images.
    pub(crate) fn cancel(&mut self) {
        self.fetches.clear();
        self.in_flight.clear();
    }

    /// Has what the server had no picture for asked for again: it may have one by
    /// now. What is on its way goes on.
    pub(crate) fn retry_missing(&mut self) {
        self.missing.clear();
        self.forgot_at = self.next_token;
    }

    /// Clears retry backoff timers (e.g. when a session restates).
    pub(crate) fn reset_retries(&mut self) {
        self.retries = Retries::default();
    }

    /// Cancels prior-session fetches and clears missing/retry state (new session).
    pub(crate) fn reset_session(&mut self) {
        self.cancel();
        self.missing.clear();
        self.retries = Retries::default();
    }

    /// Cancels in-flight work and drops every cached image from the sprite atlas.
    pub(crate) fn drain(&mut self, mut window: Option<&mut gpui::Window>, cx: &mut App) -> bool {
        self.cancel();
        if self.entries.is_empty() {
            return false;
        }
        self.bytes = 0;
        for (_, old) in self.entries.drain() {
            drop_unshared(old.image, window.as_deref_mut(), cx);
        }
        crate::platform::give_back();
        true
    }

    /// Drops cached images and clears missing, retry, protected, and size state.
    pub(crate) fn reset(&mut self, window: Option<&mut gpui::Window>, cx: &mut App) -> bool {
        let released = self.drain(window, cx);
        self.reset_session();
        self.protected.clear();
        self.sizes.clear();
        released
    }

    /// Fetches `(art, px)` if needed, landing the result and notifying on arrival.
    pub(crate) fn fetch<T: 'static>(
        &mut self,
        net: &Arc<Net>,
        art: Id,
        px: u32,
        cx: &mut gpui::Context<T>,
        cache: fn(&mut T) -> &mut Self,
    ) {
        self.fetch_with_retry(net, art, px, cx, cache, |_, wait, cx| {
            notify_after(wait, cx);
        });
    }

    /// Fetches `(art, px)` with a custom retry wakeup callback.
    pub(crate) fn fetch_with_retry<T: 'static>(
        &mut self,
        net: &Arc<Net>,
        art: Id,
        px: u32,
        cx: &mut gpui::Context<T>,
        cache: fn(&mut T) -> &mut Self,
        on_retry: fn(&mut T, Duration, &mut gpui::Context<T>),
    ) {
        let Some(token) = self.want(art, px, Instant::now()) else {
            return;
        };
        let http = Arc::clone(&net.art);
        let sizes = net.image_sizes.clone();
        let uncropped = self.uncropped;
        let read = net.rt().spawn(async move {
            if uncropped {
                let bytes = http.get(art, crate::net::bucket_in(&sizes, px)).await?;
                decode(move || decode_scan(&bytes))
                    .await
                    .ok_or(NoArt::Missing)
            } else {
                fetch_square(&http, &sizes, art, px)
                    .await
                    .map(|(image, _, bytes)| (image, bytes))
            }
        });
        self.fetches.push(read.abort_handle());
        cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |view, cx| {
                let landed = match result {
                    Ok(res) => cache(view).land(
                        art,
                        px,
                        token,
                        res.map(|(image, bytes)| (Arc::new(image), bytes)),
                        Instant::now(),
                    ),
                    Err(_) => {
                        let c = cache(view);
                        if c.in_flight.get(&(art, px)).copied() == Some(token) {
                            c.in_flight.remove(&(art, px));
                        }
                        return;
                    }
                };
                for old in landed.evicted {
                    drop_unshared(old, None, cx);
                }
                if let Some(wait) = landed.retry_after {
                    on_retry(view, wait, cx);
                }
                if landed.notify {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Fetches every art ID currently in the protected set at `px`.
    pub(crate) fn fetch_protected<T: 'static>(
        &mut self,
        net: &Arc<Net>,
        px: u32,
        cx: &mut gpui::Context<T>,
        cache: fn(&mut T) -> &mut Self,
    ) {
        let arts: Vec<Id> = self.protected.iter().copied().collect();
        for art in arts {
            self.fetch(net, art, px, cx, cache);
        }
    }
}

#[cfg(test)]
mod image_cache_tests {
    use super::*;

    fn tiny() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]))
    }

    #[test]
    fn count_lru_evicts_oldest_unprotected_and_respects_reject_unkept() {
        let mut cache = ImageCache::lru_count(2).reject_unkept();
        let (a, b, c, late) = (
            Id::from_bytes([1; 16]),
            Id::from_bytes([2; 16]),
            Id::from_bytes([3; 16]),
            Id::from_bytes([4; 16]),
        );
        let now = Instant::now();
        cache.set_protected_raw([a, b].into_iter().collect());
        let g = cache.want(a, 60, now).unwrap_or_else(|| unreachable!());
        assert!(cache.land(a, 60, g, Ok((tiny(), 4)), now).notify);
        let g = cache.want(b, 60, now).unwrap_or_else(|| unreachable!());
        assert!(cache.land(b, 60, g, Ok((tiny(), 4)), now).notify);
        // Touch `a` so `b` is older once both become unprotected.
        assert!(cache.get(a, 60).is_some());
        cache.set_protected_raw([c].into_iter().collect());
        let g_late = cache.want(late, 60, now).unwrap_or_else(|| unreachable!());
        let g_c = cache.want(c, 60, now).unwrap_or_else(|| unreachable!());
        let landed_c = cache.land(c, 60, g_c, Ok((tiny(), 4)), now);
        assert_eq!(landed_c.evicted.len(), 1);
        assert!(cache.contains(a, 60) && cache.contains(c, 60) && !cache.contains(b, 60));
        // Late arrival for an art no longer protected is rejected and returned for cleanup.
        let landed_late = cache.land(late, 60, g_late, Ok((tiny(), 4)), now);
        assert!(!landed_late.notify);
        assert_eq!(landed_late.evicted.len(), 1);
        assert!(!cache.contains(late, 60));
    }

    #[test]
    fn dpi_round_trip_obsolete_missing_does_not_discard_current_fetch() {
        let mut cache = ImageCache::default();
        let art = Id::from_bytes([7; 16]);
        let now = Instant::now();
        cache.set_sizes(&[100]);
        let first = cache.want(art, 100, now).unwrap_or_else(|| unreachable!());
        cache.set_sizes(&[200]);
        cache.set_sizes(&[100]);
        let second = cache.want(art, 100, now).unwrap_or_else(|| unreachable!());
        assert_ne!(first, second);
        // Obsolete first fetch returning Missing must neither claim `second`'s slot
        // nor mark `art` missing.
        let stale = cache.land(art, 100, first, Err(NoArt::Missing), now);
        assert!(!stale.notify);
        assert!(cache.has_in_flight());
        // Current fetch lands cleanly and is stored.
        let current = cache.land(art, 100, second, Ok((tiny(), 4)), now);
        assert!(current.notify);
        assert!(cache.contains(art, 100));
        assert!(!cache.has_in_flight());
    }

    #[test]
    fn reset_session_invalidates_prior_session_in_flight_missing() {
        let mut cache = ImageCache::default();
        let art = Id::from_bytes([8; 16]);
        let now = Instant::now();
        let session_a = cache.want(art, 100, now).unwrap_or_else(|| unreachable!());
        // Reconnect: cancels Session A's in-flight request so Session B can start immediately.
        cache.reset_session();
        let session_b = cache.want(art, 100, now).unwrap_or_else(|| unreachable!());
        // Session A's late 404 must not poison Session B's negative cache or block B's success.
        let stale = cache.land(art, 100, session_a, Err(NoArt::Missing), now);
        assert!(!stale.notify);
        let landed = cache.land(art, 100, session_b, Ok((tiny(), 4)), now);
        assert!(landed.notify);
        assert!(cache.contains(art, 100));
    }

    #[test]
    fn prune_over_drops_all_unprotected_entries_in_one_pass() {
        let mut cache = ImageCache::prune_over(2);
        let (a, b, c) = (
            Id::from_bytes([1; 16]),
            Id::from_bytes([2; 16]),
            Id::from_bytes([3; 16]),
        );
        let now = Instant::now();
        cache.set_protected_raw([a, b, c].into_iter().collect());
        for art in [a, b, c] {
            let t = cache.want(art, 60, now).unwrap_or_else(|| unreachable!());
            assert!(cache.land(art, 60, t, Ok((tiny(), 4)), now).notify);
        }
        assert_eq!(cache.len(), 3);
        let evicted = cache.set_protected_raw([a].into_iter().collect());
        assert_eq!(evicted.len(), 2);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains(a, 60));
    }

    #[test]
    fn missing_is_tracked_per_size_so_valid_sibling_size_still_fetches() {
        let mut cache = ImageCache::by_bytes(1024, 1);
        let art = Id::from_bytes([9; 16]);
        let now = Instant::now();
        cache.set_sizes(&[60, 280]);
        let t_small = cache.want(art, 60, now).unwrap_or_else(|| unreachable!());
        cache.land(art, 60, t_small, Err(NoArt::Missing), now);
        // Missing at 60 px suppresses 60 px, but must not suppress 280 px.
        assert!(cache.want(art, 60, now).is_none());
        let t_large = cache.want(art, 280, now).unwrap_or_else(|| unreachable!());
        assert!(cache.land(art, 280, t_large, Ok((tiny(), 64)), now).notify);
        assert!(cache.contains(art, 280));
    }

    #[test]
    fn byte_budget_and_dpi_sizes_evict_stale_variants_and_old_frames() {
        let mut cache = ImageCache::by_bytes(100, 1);
        let (a, b, c) = (
            Id::from_bytes([1; 16]),
            Id::from_bytes([2; 16]),
            Id::from_bytes([3; 16]),
        );
        let now = Instant::now();
        cache.set_sizes(&[100]);
        cache.begin_frame();
        let g1 = cache.want(a, 100, now).unwrap_or_else(|| unreachable!());
        assert!(cache.land(a, 100, g1, Ok((tiny(), 60)), now).notify);
        // Scale changes: 100 stays as fallback via get_any until 200 lands, then evicts 100.
        cache.set_sizes(&[200]);
        assert!(cache.get_any(a).is_some());
        let g2 = cache.want(a, 200, now).unwrap_or_else(|| unreachable!());
        let landed = cache.land(a, 200, g2, Ok((tiny(), 60)), now);
        assert_eq!(landed.evicted.len(), 1);
        assert!(!cache.contains(a, 100) && cache.contains(a, 200));
        assert_eq!(cache.bytes(), 60);
        // Advancing past frame_guard allows `a` to be evicted when `b` + `c` exceed budget.
        cache.begin_frame();
        cache.begin_frame();
        let gb = cache.want(b, 200, now).unwrap_or_else(|| unreachable!());
        let landed_b = cache.land(b, 200, gb, Ok((tiny(), 60)), now);
        assert_eq!(landed_b.evicted.len(), 1);
        assert!(!cache.contains(a, 200) && cache.contains(b, 200));
        let gc = cache.want(c, 200, now).unwrap_or_else(|| unreachable!());
        // `b` was drawn on the current frame, so frame_guard protects it from immediate eviction.
        let landed_c = cache.land(c, 200, gc, Ok((tiny(), 60)), now);
        assert!(landed_c.evicted.is_empty());
        assert!(cache.contains(b, 200) && cache.contains(c, 200));
    }
}

#[cfg(test)]
mod drop_tests {
    use super::*;

    fn tiny_image() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]))
    }

    #[test]
    fn pending_drops_waits_until_external_borrower_releases() {
        let mut queue = PendingDrops::default();
        let original = tiny_image();
        let borrower = Arc::clone(&original);
        queue.push(Arc::clone(&original));
        // Duplicate push of the same image is deduplicated.
        queue.push(original);
        assert_eq!(queue.images.len(), 1);
        assert!(queue.take_unshared().is_empty());
        drop(borrower);
        let ready = queue.take_unshared();
        assert_eq!(ready.len(), 1);
        assert!(queue.images.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    struct Hung(Option<Arc<RenderImage>>);

    impl gpui::Render for Hung {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::{ParentElement as _, Styled as _};
            let picture = self.0.clone();
            gpui::div()
                .size_full()
                .children(picture.map(|picture| crate::theme::art_image(picture, 40., 0., 1.)))
        }
    }

    #[gpui::test]
    fn picture_dropped_during_its_windows_update_leaves_the_atlas(cx: &mut gpui::TestAppContext) {
        let made = || RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(4, 4))]);
        let picture = Arc::new(made());
        let mut twin = made();
        twin.id = picture.id;
        let shown = Arc::clone(&picture);
        let (view, cx) = cx.add_window_view(|_, _| Hung(Some(shown)));
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.has_image_atlas_entry(&twin)));
        for _ in 0..2 {
            view.update(cx, |hung, cx| {
                hung.0 = None;
                cx.notify();
            });
            cx.run_until_parked();
        }
        assert_eq!(Arc::strong_count(&picture), 1);
        cx.update(|_, cx| drop_unshared(picture, None, cx));
        assert!(!cx.update(|window, _| window.has_image_atlas_entry(&twin)));
    }

    #[test]
    fn decode_holds_permit_until_blocking_work_exits_after_abort()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        rt.block_on(async {
            let limit = decoders();
            let sem = Arc::new(Semaphore::new(limit));
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let entered = Arc::new(tokio::sync::Barrier::new(limit + 1));
            let release = Arc::new(std::sync::Barrier::new(limit + 1));

            let mut aborted = Vec::new();
            for _ in 0..limit {
                let sem = Arc::clone(&sem);
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let handle = tokio::spawn(async move {
                    decode_with(sem, move || {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::runtime::Handle::current().block_on(entered.wait());
                        release.wait();
                        active.fetch_sub(1, Ordering::SeqCst);
                        Some(())
                    })
                    .await
                });
                aborted.push(handle);
            }

            // Wait until every decoder slot is occupied inside spawn_blocking,
            // then abort all async waiters.
            tokio::time::timeout(Duration::from_secs(60), entered.wait()).await?;
            for handle in aborted {
                handle.abort();
                // Each waiter is gone once it says it was cancelled.
                assert!(handle.await.is_err_and(|error| error.is_cancelled()));
            }
            // Their blocking closures still hold every permit.
            assert_eq!(sem.available_permits(), 0);

            // A new decode must not enter while the aborted blocking closures
            // still hold their owned permits.
            let extra_entered = Arc::new(AtomicUsize::new(0));
            let extra_flag = Arc::clone(&extra_entered);
            let extra_active = Arc::clone(&active);
            let extra_peak = Arc::clone(&peak);
            let extra_sem = Arc::clone(&sem);
            let extra = tokio::spawn(async move {
                decode_with(extra_sem, move || {
                    extra_flag.store(1, Ordering::SeqCst);
                    let now = extra_active.fetch_add(1, Ordering::SeqCst) + 1;
                    extra_peak.fetch_max(now, Ordering::SeqCst);
                    extra_active.fetch_sub(1, Ordering::SeqCst);
                    Some(())
                })
                .await
            });
            // sleep: time for the extra decode to enter, were a permit free.
            // A slow machine can only make this pass when it should not.
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert_eq!(extra_entered.load(Ordering::SeqCst), 0);

            // Release the blocking closures; now the queued decode completes.
            release.wait();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(60), extra).await??,
                Some(())
            );
            assert_eq!(extra_entered.load(Ordering::SeqCst), 1);
            assert!(peak.load(Ordering::SeqCst) <= limit);
            Ok(())
        })
    }

    #[test]
    fn a_cover_sent_is_held_back_only_while_the_wall_names_it_at_those_pixels() {
        let mut held = Held::default();
        let (art, other) = (Id::from_bytes([3; 16]), Id::from_bytes([4; 16]));
        let now = Instant::now();
        let wants = |ids: &[Id], px| {
            let wants = Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: ids.to_vec(),
                px,
            };
            let wanted = ids.iter().copied().collect::<HashSet<Id>>();
            (wants, wanted)
        };
        held.ended(art, 64, Read::Delivered, now);
        let (named, wanted) = wants(&[art, other], 64);
        held.settle(&named, &wanted);
        assert!(held.holds(art, 64, now));
        // Wanted at other pixels, as after a change of scale: not held.
        assert!(!held.holds(art, 200, now));
        let (scaled, wanted) = wants(&[art], 200);
        held.settle(&scaled, &wanted);
        assert!(!held.holds(art, 64, now));
        // Taken in, and so no longer named, then wanted again: read again.
        held.ended(art, 64, Read::Delivered, now);
        let (moved_on, wanted) = wants(&[other], 64);
        held.settle(&moved_on, &wanted);
        assert!(!held.holds(art, 64, now));
        // Read, but the wall moved on before it was decoded: asked for
        // again as soon as it is wanted again, as after scrolling back.
        held.ended(other, 64, Read::Dropped, now);
        assert!(!held.holds(other, 64, now));
        assert_eq!(held.wake(&named, now), None);
        // Not read: asked for again after a wait, which wakes the loader.
        held.ended(other, 64, Read::Failed, now);
        assert!(held.holds(other, 64, now));
        assert_eq!(held.wake(&named, now), Some(now + RETRY_FIRST));
    }

    #[gpui::test]
    fn missing_thumbnail_does_not_hide_the_grid_cover(cx: &mut gpui::TestAppContext) {
        let art = Id::from_bytes([7; 16]);
        let mut cache = Cache::new(1024);
        let missing = Arrived::Missing {
            art,
            px: 88,
            epoch: cache.missing_epoch,
        };
        cx.update(|cx| cache.land(missing, 300, |_| true, 0, cx));
        assert!(cache.missing.contains(&(art, 88)));
        assert!(!cache.missing.contains(&(art, 300)));
    }

    #[test]
    fn unavailable_thumbnail_falls_back_to_the_grid_once() -> std::io::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        crate::net::rt().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            let art = Id::from_bytes([9; 16]);
            let (_send, wanted) = watch::channel(Arc::new(Wants {
                ids: vec![art],
                px: 88,
                grid_px: 300,
                missing_epoch: 0,
            }));
            let (arrive, _answers) = unbounded();
            let loader = Loader {
                art: Arc::new(ArtHttp::at(endpoint)),
                sizes: vec![96, 192, 384],
                wanted,
                arrive,
                decode: Arc::new(Semaphore::new(1)),
                compressed: Arc::default(),
                counts: Arc::default(),
            };
            let serve = async {
                for size in [96, 384] {
                    let (mut socket, _) = listener.accept().await?;
                    let mut request = String::new();
                    BufReader::new(&mut socket).read_line(&mut request).await?;
                    assert!(request.contains(&format!("/{size}?")));
                    let (status, body) = if size == 96 {
                        ("404 Not Found", vec![])
                    } else {
                        ("200 OK", jpeg(size))
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(header.as_bytes()).await?;
                    socket.write_all(&body).await?;
                }
                Ok::<_, std::io::Error>(())
            };
            let fetch = async {
                assert_eq!(loader.fetch(art, 88).await.2, Read::Delivered);
                assert_eq!(loader.fetch(art, 88).await.2, Read::Delivered);
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(serve, fetch).0
            })
            .await?
        })
    }

    /// A cover that the server has since downloaded is asked for again, also where
    /// the answer that there was none is still on its way.
    #[test]
    fn missing_picture_is_asked_for_again_once_covers_change() {
        let (art, late) = (Id::from_bytes([1; 16]), Id::from_bytes([2; 16]));
        let (mut cache, now) = (ImageCache::default(), Instant::now());
        let first = cache.want(art, 64, now).unwrap_or_default();
        cache.land(art, 64, first, Err(NoArt::Missing), now);
        assert_eq!(cache.want(art, 64, now), None);
        let on_its_way = cache.want(late, 64, now).unwrap_or_default();
        cache.retry_missing();
        assert!(cache.want(art, 64, now).is_some());
        // It draws again, and so asks again.
        let landed = cache.land(late, 64, on_its_way, Err(NoArt::Missing), now);
        assert!(landed.notify);
        let again = cache.want(late, 64, now).unwrap_or_default();
        assert!(again > on_its_way);
        cache.land(late, 64, again, Err(NoArt::Missing), now);
        assert_eq!(cache.want(late, 64, now), None);
    }

    #[gpui::test]
    fn a_late_missing_response_cannot_block_a_new_catalog(cx: &mut gpui::TestAppContext) {
        let art = Id::from_bytes([7; 16]);
        let mut cache = Cache::new(1024);
        let epoch = cache.missing_epoch;
        cache.retry_missing();

        cx.update(|cx| cache.land(Arrived::Missing { art, px: 64, epoch }, 64, |_| true, 0, cx));
        assert!(!cache.missing.contains(&(art, 64)));

        // The loader may see the same wanted ID on both sides of the refresh.
        let wants = Wants {
            grid_px: 0,
            ids: vec![art],
            px: 64,
            missing_epoch: cache.missing_epoch,
        };
        let mut held = Held::default();
        let now = Instant::now();
        held.ended(art, 64, Read::Missing(epoch), now);
        held.settle(&wants, &HashSet::from([art]));
        assert!(!held.holds(art, 64, now));
    }

    /// A JPEG `side` pixels square.
    fn jpeg(side: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(side, side, image::Rgb([90, 30, 160]));
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90)
            .encode_image(&image)
            .unwrap_or_default();
        bytes
    }

    #[test]
    fn a_cover_wanted_at_other_pixels_while_it_is_read_comes_at_those()
    -> Result<(), Box<dyn std::error::Error>> {
        use futures::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            // Each request's path is told, and none is answered until
            // `open` is.
            let (asked, mut heard) = tokio::sync::mpsc::unbounded_channel::<String>();
            let (open, opened) = watch::channel(false);
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let asked = asked.clone();
                    let mut opened = opened.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        while let Ok(n) = socket.read(&mut chunk).await {
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
                            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(buf.get(..end).unwrap_or_default())
                                .into_owned();
                            buf.drain(..end + 4);
                            let _ = asked.send(head);
                            if opened.wait_for(|open| *open).await.is_err() {
                                return;
                            }
                            let body = jpeg(256);
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            if socket.write_all(reply.as_bytes()).await.is_err()
                                || socket.write_all(&body).await.is_err()
                            {
                                return;
                            }
                        }
                    });
                }
            });
            let (wants, wanted) = watch::channel(Arc::new(Wants::default()));
            let (arrive, mut arrived) = unbounded();
            let loader = Loader {
                art: Arc::new(ArtHttp::at(endpoint)),
                sizes: vec![64, 128, 256],
                wanted,
                arrive,
                decode: Arc::new(Semaphore::new(2)),
                compressed: Arc::new(std::sync::Mutex::new(Compressed::default())),
                counts: Arc::default(),
            };
            tokio::spawn(loader.run());
            let art = Id::from_bytes([7; 16]);
            wants.send_replace(Arc::new(Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: vec![art],
                px: 64,
            }));
            let head = tokio::time::timeout(Duration::from_secs(60), heard.recv()).await?;
            assert!(head.is_some_and(|head| head.contains("/64?")));
            // The scale changes while it is read.
            wants.send_replace(Arc::new(Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: vec![art],
                px: 200,
            }));
            open.send_replace(true);
            loop {
                let came = tokio::time::timeout(Duration::from_secs(60), arrived.next())
                    .await
                    .map_err(|_| "the cover never came at the pixels wanted now")?;
                match came {
                    Some(Arrived::Ready { px: 200, .. }) => break,
                    Some(_) => {}
                    None => return Err("the loader ended".into()),
                }
            }
            server.abort();
            Ok(())
        })
    }

    #[test]
    fn a_cover_skipped_before_decode_comes_when_wanted_again()
    -> Result<(), Box<dyn std::error::Error>> {
        use futures::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            let (asked, mut heard) = tokio::sync::mpsc::unbounded_channel::<String>();
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let asked = asked.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        while let Ok(n) = socket.read(&mut chunk).await {
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
                            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(buf.get(..end).unwrap_or_default())
                                .into_owned();
                            buf.drain(..end + 4);
                            let _ = asked.send(head);
                            let body = jpeg(128);
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            if socket.write_all(reply.as_bytes()).await.is_err()
                                || socket.write_all(&body).await.is_err()
                            {
                                return;
                            }
                        }
                    });
                }
            });

            // Hold the single decode permit so the fetch finishes HTTP, stores
            // compressed bytes, and waits on the decoder semaphore.
            let decode = Arc::new(Semaphore::new(1));
            let permit = Arc::clone(&decode).acquire_owned().await?;
            let counts = Arc::new(std::sync::Mutex::new(LoaderCounts::default()));
            let (wants, wanted) = watch::channel(Arc::new(Wants::default()));
            let (arrive, mut arrived) = unbounded();
            let loader = Loader {
                art: Arc::new(ArtHttp::at(endpoint)),
                sizes: vec![64, 128],
                wanted,
                arrive,
                decode: Arc::clone(&decode),
                compressed: Arc::new(std::sync::Mutex::new(Compressed::default())),
                counts: Arc::clone(&counts),
            };

            let art = Id::from_bytes([9; 16]);
            wants.send_replace(Arc::new(Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: vec![art],
                px: 64,
            }));
            // Drive one fetch directly while the single decode permit is held,
            // so scrolling away deterministically hits the `skipped_decode`
            // path (`Read::Dropped`) after compressed bytes are cached.
            let fetch = tokio::spawn(loader.fetch(art, 64));
            let _ = tokio::time::timeout(Duration::from_secs(60), heard.recv()).await?;
            let deadline = Instant::now() + Duration::from_secs(60);
            while counts.lock().map_or(0, |c| c.fetched) == 0 {
                assert!(Instant::now() < deadline, "the cover was never fetched");
                // sleep: poll until compressed bytes are stored and counted.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            wants.send_replace(Arc::new(Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: vec![],
                px: 64,
            }));
            drop(permit);
            let skipped = tokio::time::timeout(Duration::from_secs(60), fetch).await??;
            assert_eq!(skipped, (art, 64, Read::Dropped));
            assert_eq!(counts.lock().map_or(0, |c| c.skipped_decode), 1);

            // Now run the loader and reverse scroll back to `art`: it must
            // decode from the cached compressed bytes with no second HTTP read.
            tokio::spawn(loader.run());
            wants.send_replace(Arc::new(Wants {
                grid_px: 0,
                missing_epoch: 0,
                ids: vec![art],
                px: 64,
            }));
            let came = tokio::time::timeout(Duration::from_secs(60), arrived.next())
                .await
                .map_err(|_| "the cover was stranded after reversing scroll")?;
            assert!(matches!(came, Some(Arrived::Ready { art: got, px: 64, .. }) if got == art));
            assert_eq!(counts.lock().map_or(0, |c| c.fetched), 1);
            server.abort();
            Ok(())
        })
    }

    #[gpui::test]
    fn stale_scale_completion_does_not_displace_current_cover(cx: &mut gpui::TestAppContext) {
        let art = Id::from_bytes([11; 16]);
        let sharp = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(2, 2),
        )]));
        let stale = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        let mut cache = Cache::new(1024 * 1024);
        cx.update(|cx| {
            cache.land(
                Arrived::Ready {
                    art,
                    px: 200,
                    image: Arc::clone(&sharp),
                    color: gpui::rgb(0x112233),
                    bytes: 16,
                },
                200,
                |_| true,
                1,
                cx,
            );
            cache.land(
                Arrived::Ready {
                    art,
                    px: 100,
                    image: Arc::clone(&stale),
                    color: gpui::rgb(0x445566),
                    bytes: 4,
                },
                200,
                |_| true,
                2,
                cx,
            );
        });
        assert!(cache.touch(art, 200, 2));
        assert!(!cache.touch(art, 100, 2));
        assert!(
            cache
                .image(art)
                .is_some_and(|got| Arc::ptr_eq(&got, &sharp))
        );
    }

    #[test]
    fn fetch_bag_aborts_pending_tasks_on_drop() -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let mut bag = FetchBag::default();
            let task = tokio::spawn(async {
                // sleep: a task that would run a minute, for the drop to abort.
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            bag.push(task.abort_handle());
            drop(bag);
            let joined = tokio::time::timeout(Duration::from_secs(60), task).await?;
            assert!(joined.is_err());
            Ok(())
        })
    }

    #[test]
    fn abort_on_drop_cancels_underlying_task() -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let (done, mut rx) = tokio::sync::oneshot::channel::<()>();
            let handle = tokio::spawn(async move {
                let _guard = done;
                // sleep: held open until AbortOnDrop cancels it.
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            let guard = AbortOnDrop::new(handle);
            drop(guard);
            // Dropping the cancelled task drops `done`, closing `rx`.
            let res = tokio::time::timeout(Duration::from_secs(60), &mut rx).await?;
            assert!(res.is_err());
            Ok(())
        })
    }

    #[gpui::test]
    fn cache_eviction_and_drain_defer_shared_images(cx: &mut gpui::TestAppContext) {
        let img1 = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        let img2 = Arc::new(RenderImage::new(vec![image::Frame::new(
            image::RgbaImage::new(1, 1),
        )]));
        let borrower = Arc::clone(&img1);
        let art1 = Id::from_bytes([11; 16]);
        let art2 = Id::from_bytes([12; 16]);
        let mut cache = Cache::new(100);
        cx.update(|cx| {
            cache.land(
                Arrived::Ready {
                    art: art1,
                    px: 64,
                    image: Arc::clone(&img1),
                    color: gpui::rgba(0x112233ff),
                    bytes: 80,
                },
                64,
                |_| false,
                1,
                cx,
            );
            // Replace art1 while `borrower` still holds `img1`: it must wait in
            // PENDING_DROPS rather than dropping from the atlas while borrowed.
            cache.land(
                Arrived::Ready {
                    art: art1,
                    px: 128,
                    image: Arc::clone(&img2),
                    color: gpui::rgba(0x112233ff),
                    bytes: 80,
                },
                128,
                |_| false,
                5,
                cx,
            );
            assert!(waiting_drops() >= 1);
            // Evict via drain while `img2` is still held by `img2` local var.
            cache.land(
                Arrived::Ready {
                    art: art2,
                    px: 64,
                    image: Arc::new(RenderImage::new(vec![image::Frame::new(
                        image::RgbaImage::new(1, 1),
                    )])),
                    color: gpui::rgba(0x112233ff),
                    bytes: 10,
                },
                64,
                |_| false,
                10,
                cx,
            );
            cache.drain(None, cx);
            assert_eq!(cache.len(), 0);
            assert_eq!(cache.bytes(), 0);
        });
        drop(borrower);
        drop(img1);
        drop(img2);
        // Drain pending drops from our test thread-local so other tests start clean.
        PENDING_DROPS.with(|p| {
            let _ = p.borrow_mut().take_unshared();
        });
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    /// A JPEG of three bands down it, green, red and blue, each a third.
    fn banded(w: u32, h: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(w, h, |_, y| match 3 * y / h {
            0 => image::Rgb([0, 255, 0]),
            1 => image::Rgb([255, 0, 0]),
            _ => image::Rgb([0, 0, 255]),
        });
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95)
            .encode_image(&image)
            .unwrap_or_default();
        bytes
    }

    /// The pixel at `(x, y)` of a decoded picture `side` square, in BGRA.
    fn at(image: &RenderImage, side: usize, x: usize, y: usize) -> Option<[u8; 4]> {
        let bytes = image.as_bytes(0)?;
        let at = (y * side + x) * 4;
        bytes.get(at..at + 4)?.try_into().ok()
    }

    fn red(pixel: Option<[u8; 4]>) -> bool {
        matches!(pixel, Some([b, g, r, _]) if r > 200 && g < 60 && b < 60)
    }

    fn green(pixel: Option<[u8; 4]>) -> bool {
        matches!(pixel, Some([b, g, r, _]) if g > 200 && r < 60 && b < 60)
    }

    #[test]
    fn wide_images_use_only_the_advertised_buckets() {
        use crate::net::bucket_in;
        use ritornel_contract::IMAGE_SIZES;

        let legacy = IMAGE_SIZES.strip_suffix(&[2048]).unwrap_or_default();
        for (pixels, bucket) in [(760, 768), (1024, 1024), (1025, 2048), (3400, 2048)] {
            assert_eq!(bucket_in(IMAGE_SIZES, pixels), bucket);
            assert_eq!(bucket_in(legacy, pixels), bucket.min(1024));
        }
    }

    #[test]
    fn scans_keep_both_edges() {
        for (w, h) in [(100, 300), (300, 100)] {
            let decoded = decode_scan(&banded(w, h));
            assert!(decoded.is_some());
            let Some((image, bytes)) = decoded else {
                return;
            };
            let size = image.size(0);
            assert_eq!((size.width.0, size.height.0), (w as i32, h as i32));
            assert_eq!(bytes, (w * h * 4) as usize);
            assert!(green(at(&image, w as usize, 10, 2)));
            assert!(red(at(&image, w as usize, 10, h as usize / 2)));
        }
    }

    #[test]
    fn a_tall_picture_is_cut_square_30_percent_down_not_squashed() {
        // 100 by 300, made 50 square: rows 60 to 160, green above red, the
        // edge at row 20 of 50. Cut at the middle it would be all red; at
        // 25% or 35% the edge would be at 25 or 15; squashed, its foot blue.
        let decoded = decode_cover(&banded(100, 300), 50);
        assert!(decoded.is_some(), "not decoded");
        let Some((image, _, _)) = decoded else { return };
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (50, 50));
        for y in [2, 17] {
            assert!(
                green(at(&image, 50, 25, y)),
                "{y}: {:?}",
                at(&image, 50, 25, y)
            );
        }
        for y in [23, 47] {
            assert!(
                red(at(&image, 50, 25, y)),
                "{y}: {:?}",
                at(&image, 50, 25, y)
            );
        }
    }

    #[test]
    fn a_wide_picture_is_cut_square_at_its_middle() {
        // Three bands across, 300 by 100, made 50 square: the middle band.
        let image = image::RgbImage::from_fn(300, 100, |x, _| match x / 100 {
            0 => image::Rgb([0, 255, 0]),
            1 => image::Rgb([255, 0, 0]),
            _ => image::Rgb([0, 0, 255]),
        });
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95)
            .encode_image(&image)
            .unwrap_or_default();
        let decoded = decode_cover(&bytes, 50);
        assert!(decoded.is_some(), "not decoded");
        let Some((image, _, _)) = decoded else { return };
        for x in [3, 25, 46] {
            assert!(
                red(at(&image, 50, x, 25)),
                "{x}: {:?}",
                at(&image, 50, x, 25)
            );
        }
    }

    #[test]
    fn a_picture_too_short_once_cut_square_is_asked_for_again_larger() {
        let sizes = [64, 96, 128, 192, 256, 384, 512, 768, 1024];
        // Tall, sent at 384 on its longer side: 192 wide, short of a 300
        // slot; 600 wanted along its longer side, so 768.
        assert_eq!(sharper(&banded(192, 384), 300, 384, &sizes), Some(768));
        // Wide, the same.
        assert_eq!(sharper(&banded(384, 192), 300, 384, &sizes), Some(768));
        // Square, or wide enough already: none.
        assert_eq!(sharper(&banded(384, 384), 300, 384, &sizes), None);
        assert_eq!(sharper(&banded(320, 384), 300, 384, &sizes), None);
        // Sent smaller than asked: the server has no larger one.
        assert_eq!(sharper(&banded(100, 200), 300, 384, &sizes), None);
        // At the largest size already: none larger.
        assert_eq!(sharper(&banded(512, 1024), 760, 1024, &sizes), None);
        // Thinner than the largest size can cover: the largest.
        assert_eq!(sharper(&banded(96, 384), 300, 384, &sizes), Some(1024));
        // A slot larger than every size: none larger to ask for.
        assert_eq!(sharper(&banded(512, 1024), 1200, 1024, &sizes), None);
    }

    #[test]
    fn a_thin_picture_is_still_made_its_slots_size() {
        for (w, h) in [(1, 300), (300, 1), (40, 40)] {
            let decoded = decode_cover(&banded(w, h), 50);
            assert!(decoded.is_some(), "{w}x{h} not decoded");
            let Some((image, _, _)) = decoded else { return };
            let size = image.size(0);
            let side = if w > 50 || h > 50 {
                50
            } else {
                w.min(h) as i32
            };
            assert_eq!((size.width.0, size.height.0), (side, side), "{w}x{h}");
        }
    }

    #[test]
    fn a_cover_that_could_not_be_read_waits_longer_each_time_until_it_is_read() {
        let mut retries = Retries::default();
        let art = Id::from_bytes([3; 16]);
        let other = Id::from_bytes([4; 16]);
        let now = Instant::now();
        assert!(!retries.waits(art, now));
        let waits: Vec<Duration> = (0..9).map(|_| retries.failed(art, now)).collect();
        let secs: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 64, 64, 64, 64]);
        assert!(retries.waits(art, now));
        assert!(!retries.waits(art, now + RETRY_MOST));
        assert!(!retries.waits(other, now));
        // The loader wakes for the first still wanted.
        retries.failed(other, now);
        assert_eq!(retries.next(&[art, other], now), Some(now + RETRY_FIRST));
        assert_eq!(retries.next(&[art], now), Some(now + RETRY_MOST));
        assert_eq!(retries.next(&[], now), None);
        // Read at last, it starts again from the first wait.
        retries.read(art);
        assert!(!retries.waits(art, now));
        assert_eq!(retries.failed(art, now), RETRY_FIRST);
    }
}
