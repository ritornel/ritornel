//! A master still on its way to this server, read as it comes: on a
//! satellite, one its hub sends. See "Progressive masters" in
//! docs/internals/playback.md.
//!
//! The file is as long as the master from the start, and which of its bytes
//! have come is kept beside it. A read waits inside itself for bytes that
//! have not, and never ends or fails for want of them: a decoder shown either
//! loses samples or takes the track to be over. What fetches the bytes asks
//! [`Arriving::next`] for what to fetch, which puts what a reader waits for
//! first.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Error, ErrorKind};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::renderer::FileFacts;

/// What is fetched at a place nothing before has come to, as a decoder's
/// search for a position reads: one request of this many bytes.
const BLOCK: u64 = 64 * 1024;

/// The end of a master, which a decoder reads before it plays the start:
/// tags, an MP4's index, or an Ogg's last page.
const TAIL: u64 = 128 * 1024;

/// How far ahead of what is being fetched a reader may wait without it being
/// left for what the reader waits for.
const NEAR: u64 = 256 * 1024;

/// How often a wait looks again at whether it is still wanted.
const LOOK: Duration = Duration::from_millis(50);

/// What leaving out bytes costs, in the time a request takes to be answered:
/// a new connection in place of the one that is dropped, and what is asked on it.
const ANSWERS: f64 = 4.0;

/// A master still on its way.
#[derive(Debug)]
pub struct Arriving {
    file: File,
    len: u64,
    /// How many bytes a decoder that ran out waits to have again before it
    /// goes on, so that a slow link is heard as one gap and not many.
    lead: u64,
    /// [`BLOCK`] and [`TAIL`], but for a test.
    block: u64,
    tail: u64,
    state: Mutex<State>,
    came: Condvar,
    asked: Notify,
}

/// One blocked reader's offset and the byte position that unblocks it.
#[derive(Debug, Clone, Copy)]
struct Waiter {
    at: u64,
    enough: u64,
}

#[derive(Debug, Default)]
struct State {
    /// What has come, as ranges that do not touch, by their starts.
    here: BTreeMap<u64, u64>,
    /// Where each reader that waits does, and how far it needs bytes to go on.
    waiting: BTreeMap<u64, Waiter>,
    readers: u64,
    /// Where the last read ended.
    read_to: u64,
    /// Why no more is coming for now.
    cut_off: Option<String>,
    link: Link,
    /// Where a reader goes on past what it does not need: no search.
    goes_on_at: Option<u64>,
    /// The file's facts, once it is whole.
    whole: Option<FileFacts>,
}

/// What the requests so far show of the link.
#[derive(Debug, Default)]
struct Link {
    /// When the newest request was made, or bytes last came for it.
    since: Option<Instant>,
    answered: bool,
    /// How long a request took to be answered.
    answer: Duration,
    /// How many bytes came after the first of each, and how long they took.
    bytes: u64,
    spent: Duration,
    /// Where a test says it: how many bytes it does not yet pay to leave out.
    #[cfg(test)]
    brings_at_once: Option<u64>,
}

impl Link {
    fn arrived(&mut self, bytes: u64, now: Instant) {
        let Some(since) = self.since.replace(now) else {
            return;
        };
        if std::mem::replace(&mut self.answered, true) {
            self.bytes += bytes;
            self.spent += now - since;
        } else {
            self.answer = now - since;
        }
    }

    /// Whether `bytes` more take longer to come than it does to leave them out.
    fn is_slow_for(&self, bytes: u64) -> bool {
        #[cfg(test)]
        if let Some(at_once) = self.brings_at_once {
            return bytes > at_once;
        }
        self.spent.as_secs_f64() * bytes as f64
            > ANSWERS * self.answer.as_secs_f64() * self.bytes as f64
    }
}

impl State {
    /// The first byte at or after `at` that has not come.
    fn missing_from(&self, at: u64) -> u64 {
        match self.here.range(..=at).next_back() {
            Some((_, end)) if *end > at => *end,
            _ => at,
        }
    }

    /// Where what has come after `at`, which has not, begins again.
    fn here_after(&self, at: u64) -> Option<u64> {
        self.here.range(at..).next().map(|(start, _)| *start)
    }

    /// The first missing byte needed by the newest unsatisfied waiter, if any.
    fn prioritized_missing(&self, len: u64) -> Option<u64> {
        self.waiting.values().rev().find_map(|waiter| {
            let missing = self.missing_from(waiter.at);
            (missing < waiter.enough.min(len)).then_some(missing)
        })
    }

    /// Start of a non-zero arrived island ending at `at`, if one exists.
    fn island_before(&self, at: u64) -> Option<u64> {
        self.here
            .range(..at)
            .next_back()
            .and_then(|(&start, &end)| (start > 0 && end == at).then_some(start))
    }

    fn add(&mut self, range: Range<u64>) {
        let (mut start, mut end) = (range.start, range.end);
        if start >= end {
            return;
        }
        if let Some((before, reached)) = self.here.range(..=start).next_back()
            && *reached >= start
        {
            start = *before;
            end = end.max(*reached);
        }
        while let Some((next, reached)) = self.here.range(start..=end).next() {
            let (next, reached) = (*next, *reached);
            end = end.max(reached);
            self.here.remove(&next);
        }
        self.here.insert(start, end);
    }
}

/// One master on its way is another only if it is the same one.
impl PartialEq for Arriving {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Arriving {}

impl Arriving {
    /// A master of `len` bytes, none of which has come, to be read from
    /// `file`, which is empty. A decoder that runs out waits for `lead` bytes.
    pub fn new(file: File, len: u64, lead: u64) -> std::io::Result<Self> {
        file.set_len(len)?;
        Ok(Self {
            file,
            len,
            lead,
            block: BLOCK,
            tail: TAIL,
            state: Mutex::default(),
            came: Condvar::new(),
            asked: Notify::new(),
        })
    }

    fn lock(&self) -> std::io::Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| Error::other("arriving state poisoned"))
    }

    pub fn size_bytes(&self) -> u64 {
        self.len
    }

    /// The byte length of one search block.
    pub fn block_bytes(&self) -> u64 {
        self.block
    }

    /// Whether nothing of it has come.
    pub fn is_empty(&self) -> bool {
        self.lock().is_ok_and(|state| state.here.is_empty())
    }

    /// Whether all its bytes have come, kept or not.
    pub fn is_whole(&self) -> bool {
        self.lock().is_ok_and(|s| s.missing_from(0) >= self.len)
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        if let Ok(mut state) = self.lock() {
            f(&mut state);
        }
    }

    /// `range` has been written to the file.
    pub fn arrived(&self, range: Range<u64>) {
        self.update(|s| {
            s.link.arrived(range.end - range.start, Instant::now());
            s.add(range.start..range.end.min(self.len));
            s.cut_off = None;
        });
        self.came.notify_all();
    }

    /// No more is coming for now, for this reason. What waits goes on waiting.
    pub fn cut_off(&self, why: String) {
        self.update(|s| s.cut_off = Some(why));
        self.came.notify_all();
    }

    /// More is coming again.
    pub fn resumed(&self) {
        self.update(|s| s.cut_off = None);
    }

    /// All of it has come, and the file is as `facts` says from now on.
    pub fn finished(&self, facts: FileFacts) {
        self.update(|s| s.whole = Some(facts));
    }

    /// The file's facts, once it is whole.
    pub fn facts(&self) -> Option<FileFacts> {
        self.lock().ok().and_then(|state| state.whole)
    }

    /// The file, which is read where it is and not where its path leads.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// The bytes to fetch next, or `Ok(None)` once all have come: what the
    /// newest unsatisfied waiter needs first, then what follows the latest
    /// waiter or last read, then what was passed over. A reader waiting far
    /// from anything that has come is a search and gets one [`BLOCK`];
    /// follow-up fetches after a non-zero island stay capped to one [`BLOCK`]
    /// until reading advances past that first block. The end is fetched
    /// [`TAIL`] at a time. Returns an error if the internal mutex is poisoned
    /// so a failure never masquerades as completion.
    pub fn next(&self) -> std::io::Result<Option<Range<u64>>> {
        let mut state = self.lock()?;
        (state.link.since, state.link.answered) = (Some(Instant::now()), false);
        let state = &*state;
        let gap = |from: u64| {
            let start = state.missing_from(from);
            let end = state.here_after(start).unwrap_or(self.len);
            (start < self.len).then_some(start..end)
        };
        if let Some(wanted) = state.prioritized_missing(self.len).and_then(&gap) {
            let follows = wanted.start == 0
                || state.goes_on_at == Some(wanted.start)
                || state.missing_from(wanted.start - 1) > wanted.start - 1;
            if follows {
                return Ok(Some(wanted));
            }
            let tail = self.len.saturating_sub(self.tail);
            if wanted.start >= tail {
                return Ok(gap(tail));
            }
            return Ok(Some(
                wanted.start..wanted.end.min(wanted.start + self.block),
            ));
        }
        let from = state
            .waiting
            .values()
            .next_back()
            .map_or(state.read_to, |waiter| waiter.at);
        let Some(range) = gap(from).or_else(|| gap(0)) else {
            return Ok(None);
        };
        if state
            .island_before(range.start)
            .is_some_and(|start| from < start.saturating_add(self.block))
        {
            return Ok(Some(range.start..range.end.min(range.start + self.block)));
        }
        Ok(Some(range))
    }

    /// Whether a reader that needs none of `unneeded` goes on after it: where
    /// what follows is here, or comes sooner if asked for now. Opened again, it
    /// goes on wherever it did before.
    pub(crate) fn passes_over(&self, unneeded: Range<u64>) -> bool {
        let Ok(mut state) = self.lock() else {
            return false;
        };
        let missing = unneeded.end - state.missing_from(unneeded.start).min(unneeded.end);
        let here = unneeded.end >= self.len || state.missing_from(unneeded.end) > unneeded.end;
        if !here && state.link.is_slow_for(missing) {
            state.goes_on_at = Some(unneeded.end);
        }
        here || state.goes_on_at == Some(unneeded.end)
    }

    /// Whether a fetch that has reached `at` on its way to `end` is to be left
    /// for what the prioritized waiter needs elsewhere.
    pub fn is_wanted_elsewhere(&self, at: u64, end: u64) -> bool {
        let Ok(state) = self.lock() else {
            return false;
        };
        state
            .prioritized_missing(self.len)
            .is_some_and(|missing| !(at..end.min(at.saturating_add(NEAR))).contains(&missing))
    }

    /// Resolves when a reader begins to wait.
    pub async fn wanted(&self) {
        self.asked.notified().await;
    }

    /// Reads at `at`, which is before the end, waiting as `wait` says.
    pub(crate) fn read_at(
        &self,
        buffer: &mut [u8],
        at: u64,
        wait: &Wait,
    ) -> std::io::Result<usize> {
        let mut state = self.lock()?;
        let mut reader = None;
        // What has come, which is not taken up until enough has, once a
        // decoder has run out.
        let mut enough = at + 1;
        let end = loop {
            let here = |state: &State| {
                let end = state.missing_from(at);
                let enough = end >= enough.min(self.len);
                (enough || (end > at && state.cut_off.is_some())).then_some(end)
            };
            if let Some(end) = here(&state) {
                break end;
            }
            // Not with the state held: whether it is wanted may be the
            // player's to say, and the player reads with itself held.
            let cut_off = state.cut_off.clone();
            drop(state);
            let gives_up = wait.gives_up(cut_off.as_deref());
            state = self.lock()?;
            if let Some(end) = here(&state) {
                break end;
            }
            if let Some(gave_up) = gives_up {
                if let Some(reader) = reader {
                    state.waiting.remove(&reader);
                    if !state.waiting.is_empty() {
                        self.asked.notify_one();
                    }
                }
                wait.note(gave_up);
                return Err(Error::new(ErrorKind::WouldBlock, "the bytes are not here"));
            }
            if reader.is_none() {
                let number = state.readers;
                state.readers += 1;
                if wait.playing.get().is_some() {
                    enough = at.saturating_add(self.lead);
                }
                state.waiting.insert(number, Waiter { at, enough });
                reader = Some(number);
                self.asked.notify_one();
            }
            wait.starves(state.cut_off.as_deref());
            (state, _) = self
                .came
                .wait_timeout(state, LOOK)
                .map_err(|_| Error::other("arriving state poisoned"))?;
        };
        if let Some(reader) = reader {
            state.waiting.remove(&reader);
            if !state.waiting.is_empty() {
                self.asked.notify_one();
            }
            wait.goes_on();
        }
        let room = usize::try_from(end - at).unwrap_or(usize::MAX);
        let room = room.min(buffer.len());
        state.read_to = at + room as u64;
        drop(state);
        let Some(buffer) = buffer.get_mut(..room) else {
            return Ok(0);
        };
        crate::platform::read_at(&self.file, buffer, at)
    }
}

/// Why a read gave up on bytes that had not come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GaveUp {
    /// It is not one that waits.
    NotHere,
    /// What it read for is no longer wanted.
    Unwanted,
    /// No more was coming.
    CutOff(String),
}

/// Starvation state shared between a decode thread, its output callback, and
/// the control thread: whether the decode thread is waiting for arriving bytes,
/// why no more is coming, and how many frames have been written to and taken
/// from the ring. While the decoder waits, the output runs dry for want of
/// bytes through no fault of the pipeline's.
#[derive(Debug, Default)]
pub(crate) struct Starving {
    waits: AtomicBool,
    /// Frames the decode thread has committed (or is about to commit) to the
    /// ring, incremented before `chunk.commit_all()` so `taken <= written`
    /// holds at every instant.
    written: AtomicU64,
    /// Frames the output callback has consumed from the ring.
    taken: AtomicU64,
    cut_off: Mutex<Option<String>>,
}

impl Starving {
    /// Whether it waits, or has handed nothing over since.
    pub(crate) fn waits(&self) -> bool {
        self.waits.load(Ordering::SeqCst)
    }

    /// Counts `frames` before they are committed to the ring, keeping
    /// `taken <= written` invariant across decode and callback threads.
    pub(crate) fn note_written(&self, frames: u64) {
        self.written.fetch_add(frames, Ordering::SeqCst);
    }

    /// Records the total frames the output callback has read from this feed.
    pub(crate) fn set_taken(&self, frames: u64) {
        self.taken.store(frames, Ordering::SeqCst);
    }

    /// Whether the decoder waits for bytes and the output callback has taken
    /// every frame the decoder wrote to the ring.
    ///
    /// `taken` is read first and `written` last, and neither falls while
    /// `taken <= written` always holds (`note_written` precedes
    /// `chunk.commit_all()`), so if they match they also matched when `waits`
    /// was read, with no unread frames in the ring.
    pub(crate) fn is_starved(&self) -> bool {
        let taken = self.taken.load(Ordering::SeqCst);
        let waits = self.waits.load(Ordering::SeqCst);
        let written = self.written.load(Ordering::SeqCst);
        waits && taken == written
    }

    /// It has handed over what it waited for, or has no more to.
    pub(crate) fn fed(&self) {
        self.waits.store(false, Ordering::SeqCst);
    }

    /// It waits, and no more is coming for this reason, if none is.
    pub(crate) fn starves(&self, cut_off: Option<&str>) {
        self.waits.store(true, Ordering::SeqCst);
        self.set_cut_off(cut_off);
    }

    fn set_cut_off(&self, why: Option<&str>) {
        if let Ok(mut cut_off) = self.cut_off.lock() {
            *cut_off = why.map(str::to_owned);
        }
    }

    /// Why no more is coming, if the output is starved on the wait that set it.
    ///
    /// Rechecking [`is_starved`](Self::is_starved) while holding `cut_off`
    /// ensures the reason cannot come from a later wait whose frames written
    /// to the ring have not yet been taken by the callback: leaving a wait
    /// calls `set_cut_off(None)` under this lock before returning bytes to
    /// decode, and the decode thread counts its frames with `note_written`
    /// before it can enter a new wait.
    pub(crate) fn cut_off(&self) -> Option<String> {
        let cut_off = self.cut_off.lock().ok()?;
        let why = cut_off.as_deref()?;
        self.is_starved().then(|| why.to_owned())
    }
}

/// How one reader of a master on its way waits. On the control thread, with
/// the player held, it does not; off it, until it is no longer wanted or no
/// more is coming; and a decode thread, for as long as it is not stopped.
#[derive(Default)]
pub(crate) struct Wait {
    wanted: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    playing: OnceLock<(Arc<Starving>, Arc<AtomicBool>)>,
    gave_up: OnceLock<GaveUp>,
}

impl std::fmt::Debug for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wait")
            .field("playing", &self.playing.get().is_some())
            .field("gave_up", &self.gave_up.get())
            .finish_non_exhaustive()
    }
}

impl Wait {
    /// Waits for as long as `wanted` says, off the player.
    pub(crate) fn while_wanted(wanted: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            wanted: Some(Box::new(wanted)),
            ..Self::default()
        }
    }

    /// From now on it is read by a decode thread, which waits until `stop`.
    pub(crate) fn play(&self, starving: Arc<Starving>, stop: Arc<AtomicBool>) {
        let _ = self.playing.set((starving, stop));
    }

    /// Why a read of it gave up, if one did: what came of that read is then no
    /// fault of the file's.
    pub(crate) fn gave_up(&self) -> Option<&GaveUp> {
        self.gave_up.get()
    }

    fn note(&self, gave_up: GaveUp) {
        let _ = self.gave_up.set(gave_up);
        self.goes_on();
    }

    fn gives_up(&self, cut_off: Option<&str>) -> Option<GaveUp> {
        if let Some((_, stop)) = self.playing.get() {
            return stop.load(Ordering::SeqCst).then_some(GaveUp::Unwanted);
        }
        let Some(wanted) = &self.wanted else {
            return Some(GaveUp::NotHere);
        };
        if let Some(why) = cut_off {
            return Some(GaveUp::CutOff(why.to_owned()));
        }
        (!wanted()).then_some(GaveUp::Unwanted)
    }

    /// Its read waits.
    fn starves(&self, cut_off: Option<&str>) {
        if let Some((starving, _)) = self.playing.get() {
            starving.starves(cut_off);
        }
    }

    /// Its read waits no longer. What it reads is still to be handed over.
    fn goes_on(&self) {
        if let Some((starving, _)) = self.playing.get() {
            starving.set_cut_off(None);
        }
    }
}

#[cfg(test)]
impl Arriving {
    /// A master made at `path`, fetched in blocks this small, and its tail
    /// too.
    pub(crate) fn made(path: &std::path::Path, len: u64, lead: u64, block: u64) -> Self {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        let mut made = Self::new(file, len, lead).unwrap();
        (made.block, made.tail) = (block, block);
        made
    }

    /// Brings what is asked for next of `whole`, `piece` bytes of it at most.
    /// Whether any was left to bring.
    pub(crate) fn bring(&self, whole: &[u8], piece: usize) -> bool {
        use std::io::{Seek, SeekFrom, Write};
        let Some(range) = self.next().ok().flatten() else {
            return false;
        };
        let start = usize::try_from(range.start).unwrap();
        let end = usize::try_from(range.end).unwrap().min(start + piece);
        // Readers read where they say, so the file's own place is free.
        (&self.file).seek(SeekFrom::Start(range.start)).unwrap();
        (&self.file).write_all(&whole[start..end]).unwrap();
        self.arrived(range.start..end as u64);
        true
    }

    /// Makes the link as slow as asking on it is quick, whatever comes next.
    pub(crate) fn slow(&self) {
        self.slow_past(0);
    }

    /// As [`slow`](Self::slow), but for what is no more than this many bytes.
    pub(crate) fn slow_past(&self, bytes: u64) {
        self.state.lock().unwrap().link.brings_at_once = Some(bytes);
    }

    /// How much of it has come.
    pub(crate) fn come(&self) -> u64 {
        let Ok(state) = self.state.lock() else {
            return 0;
        };
        state.here.iter().map(|(start, end)| end - start).sum()
    }

    /// Whether a waiting reader still lacks `bytes` contiguous bytes at its offset.
    pub(crate) fn waits_for_bytes(&self, bytes: u64) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        state.waiting.values().any(|waiter| {
            let wanted = waiter.at.saturating_add(bytes).min(self.len);
            state.missing_from(waiter.at) < wanted
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::StopOnDrop;

    fn arriving(len: u64) -> (Arriving, tempfile::TempDir) {
        let scratch = crate::testing::scratch();
        let made = Arriving::made(&scratch.path().join("master.part"), len, 1, BLOCK);
        (Arriving { tail: TAIL, ..made }, scratch)
    }

    /// As a reader at `at` waits: what is fetched then.
    fn asked_at(arriving: &Arriving, at: u64) -> Option<Range<u64>> {
        arriving
            .state
            .lock()
            .unwrap()
            .waiting
            .insert(7, Waiter { at, enough: at + 1 });
        let next = arriving.next().unwrap();
        arriving.state.lock().unwrap().waiting.clear();
        next
    }

    #[test]
    fn what_has_come_is_joined_where_it_touches_and_what_has_not_is_known() {
        let mut state = State::default();
        for range in [10..20, 30..40, 20..25, 5..10, 24..31, 50..50] {
            state.add(range);
        }
        assert_eq!(state.here, BTreeMap::from([(5, 40)]));
        assert_eq!(state.missing_from(0), 0);
        assert_eq!(state.missing_from(5), 40);
        assert_eq!(state.missing_from(40), 40);
        state.add(60..70);
        assert_eq!(state.here_after(40), Some(60));
        assert_eq!(state.here_after(70), None);
    }

    #[test]
    fn what_a_reader_waits_for_is_fetched_first_and_what_was_passed_over_last() {
        let len = 4 << 20;
        let (arriving, _scratch) = arriving(len);
        // Nothing read yet, all of it in order.
        assert_eq!(arriving.next().unwrap(), Some(0..len));
        // The end at once, and the start up to it.
        assert_eq!(asked_at(&arriving, len - 128), Some(len - TAIL..len));
        arriving.arrived(len - TAIL..len);
        assert_eq!(asked_at(&arriving, 0), Some(0..len - TAIL));
        arriving.arrived(0..1000);
        assert_eq!(asked_at(&arriving, 1000), Some(1000..len - TAIL));
        // A search asks for a block, and what follows it for all there is.
        let far = 2 << 20;
        assert_eq!(asked_at(&arriving, far), Some(far..far + BLOCK));
        arriving.arrived(far..far + BLOCK);
        assert_eq!(
            asked_at(&arriving, far + BLOCK),
            Some(far + BLOCK..len - TAIL)
        );
        // One that waits for what is nearly here goes on.
        arriving.state.lock().unwrap().waiting.insert(
            7,
            Waiter {
                at: 1000,
                enough: 1001,
            },
        );
        assert!(!arriving.is_wanted_elsewhere(900, len));
        assert!(arriving.is_wanted_elsewhere(2000, len));
        assert!(arriving.is_wanted_elsewhere(0, 1000));
        arriving.state.lock().unwrap().waiting.clear();
        // A satisfied search waiter does not trigger an unbounded range or
        // pull an unrelated fetch away before the reader wakes.
        arriving.state.lock().unwrap().waiting.insert(
            7,
            Waiter {
                at: far,
                enough: far + 1,
            },
        );
        assert!(!arriving.is_wanted_elsewhere(0, 1000));
        assert_eq!(arriving.next().unwrap(), Some(far + BLOCK..far + 2 * BLOCK));
        arriving.state.lock().unwrap().waiting.clear();
        // With none waiting inside a single search block, keep to one block
        // until reading advances past it; then fetch the rest and what was
        // passed over.
        arriving.state.lock().unwrap().read_to = far + 10;
        assert_eq!(arriving.next().unwrap(), Some(far + BLOCK..far + 2 * BLOCK));
        arriving.state.lock().unwrap().read_to = far + BLOCK;
        assert_eq!(arriving.next().unwrap(), Some(far + BLOCK..len - TAIL));
        arriving.arrived(far + BLOCK..len);
        assert_eq!(arriving.next().unwrap(), Some(1000..far));
        arriving.arrived(1000..far);
        assert_eq!(arriving.next().unwrap(), None);
    }

    #[test]
    fn link_is_slow_where_bytes_take_longer_than_four_answers() {
        let mut link = Link::default();
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        // Nothing is known, not even that anything was asked.
        link.arrived(1, at(0));
        assert!(!link.is_slow_for(u64::MAX));
        // An answer in 100 ms, then 1,000 bytes a millisecond.
        for asked in [1_000, 5_000] {
            (link.since, link.answered) = (Some(at(asked)), false);
            link.arrived(7, at(asked + 100));
            // Never judged by the first bytes alone.
            assert_eq!(link.is_slow_for(u64::MAX), asked > 1_000);
            link.arrived(20_000, at(asked + 120));
            link.arrived(30_000, at(asked + 150));
        }
        assert!(!link.is_slow_for(400_000));
        assert!(link.is_slow_for(400_100));
    }

    #[test]
    fn what_is_not_needed_is_passed_over_once_for_every_reader() {
        let len = 4 << 20;
        let (arriving, _scratch) = arriving(len);
        let cover = 1000..2 << 20;
        arriving.arrived(0..2000);
        // Not where waiting is as quick, or nothing is known.
        assert!(!arriving.passes_over(cover.clone()));
        arriving.next().unwrap();
        arriving.arrived(2000..3000);
        arriving.arrived(3000..4000);
        arriving.slow();
        assert!(arriving.passes_over(cover.clone()));
        // What follows is no search: all of it is asked for at once.
        assert_eq!(asked_at(&arriving, cover.end), Some(cover.end..len));
        // Opened again it goes the same way, however quick the link is now.
        arriving.state.lock().unwrap().link = Link::default();
        assert!(arriving.passes_over(cover.clone()));
        arriving.state.lock().unwrap().goes_on_at = None;
        assert!(!arriving.passes_over(cover.clone()));
        arriving.arrived(cover.end..cover.end + 1);
        assert!(arriving.passes_over(cover));
        // Nothing follows the end.
        assert!(arriving.passes_over(5000..len));
    }

    #[test]
    fn two_distant_waiters_do_not_livelock_and_both_progress() {
        let len = 4 << 20;
        let lead = 128 << 10;
        let (mut arriving, _scratch) = arriving(len);
        arriving.lead = lead;
        let early = 128 << 10;
        let late = (2 << 20) + (512 << 10);
        arriving.arrived(0..early);
        arriving.arrived(2 << 20..late);
        {
            let mut state = arriving.state.lock().unwrap();
            // Older waiter at 128 KiB (e.g. lookahead on repeat-one), newer
            // playing waiter at 2.5 MiB needing its lead.
            state.waiting.insert(
                1,
                Waiter {
                    at: early,
                    enough: early + 1,
                },
            );
            state.waiting.insert(
                2,
                Waiter {
                    at: late,
                    enough: late + lead,
                },
            );
        }
        let selected = arriving.next().unwrap().unwrap();
        assert_eq!(selected, late..len);
        // The older waiter must not veto the range selected for the newer one.
        assert!(!arriving.is_wanted_elsewhere(selected.start, selected.end));
        // Partial progress toward the playing waiter's lead still stays on it.
        arriving.arrived(late..late + (32 << 10));
        assert!(!arriving.is_wanted_elsewhere(late + (32 << 10), selected.end));
        // Once the newer waiter's lead arrives, the older waiter takes priority.
        arriving.arrived(late + (32 << 10)..late + lead);
        assert!(arriving.is_wanted_elsewhere(late + lead, selected.end));
        assert_eq!(arriving.next().unwrap(), Some(early..2 << 20));
        // And the range selected for the older waiter is not vetoed either.
        assert!(!arriving.is_wanted_elsewhere(early, 2 << 20));
    }

    #[test]
    fn a_read_gives_what_is_here_and_gives_up_only_as_its_wait_says() {
        let (arriving, _scratch) = arriving(100);
        arriving.arrived(0..10);
        let mut buffer = [0; 64];
        let control = Wait::default();
        assert_eq!(arriving.read_at(&mut buffer, 4, &control).unwrap(), 6);
        assert_eq!(control.gave_up(), None);
        assert!(arriving.read_at(&mut buffer, 10, &control).is_err());
        assert_eq!(control.gave_up(), Some(&GaveUp::NotHere));

        let unwanted = Wait::while_wanted(|| false);
        assert!(arriving.read_at(&mut buffer, 10, &unwanted).is_err());
        assert_eq!(unwanted.gave_up(), Some(&GaveUp::Unwanted));
        arriving.cut_off("the hub has gone".to_owned());
        let wanted = Wait::while_wanted(|| true);
        assert!(arriving.read_at(&mut buffer, 10, &wanted).is_err());
        assert_eq!(
            wanted.gave_up(),
            Some(&GaveUp::CutOff("the hub has gone".to_owned()))
        );
        assert_eq!(arriving.state.lock().unwrap().waiting.len(), 0);

        // A decode thread waits though nothing is coming, and says so.
        let (starving, stop) = (Arc::new(Starving::default()), Arc::default());
        let playing = Wait::default();
        playing.play(Arc::clone(&starving), Arc::clone(&stop));
        std::thread::scope(|scope| {
            let stop_reader = StopOnDrop(&stop);
            let read = scope.spawn(|| arriving.read_at(&mut [0; 64], 10, &playing));
            while starving.cut_off().is_none() {
                std::thread::yield_now();
            }
            assert!(starving.waits());
            arriving.arrived(10..20);
            assert_eq!(read.join().unwrap().unwrap(), 10);
            // Until what came is handed over.
            assert!(starving.waits());
            assert_eq!(starving.cut_off(), None);
            starving.fed();
            assert!(!starving.waits());
            let read = scope.spawn(|| arriving.read_at(&mut [0; 64], 20, &playing));
            while !starving.waits() {
                std::thread::yield_now();
            }
            drop(stop_reader);
            assert!(read.join().unwrap().is_err());
        });
    }

    #[test]
    fn whether_a_read_is_wanted_is_asked_with_nothing_held() {
        let (arriving, _scratch) = arriving(100);
        let arriving = Arc::new(arriving);
        let asks = Arc::clone(&arriving);
        // As the player's lock is taken by what reads with the player held.
        let wait = Wait::while_wanted(move || asks.is_empty());
        std::thread::scope(|scope| {
            let read = scope.spawn(|| arriving.read_at(&mut [0; 64], 10, &wait));
            while !arriving.waits_for_bytes(1) {
                std::thread::yield_now();
            }
            arriving.arrived(50..60);
            assert!(read.join().unwrap().is_err());
        });
        assert_eq!(wait.gave_up(), Some(&GaveUp::Unwanted));
    }

    #[test]
    fn a_decoder_that_ran_out_waits_for_its_lead() {
        let (mut arriving, _scratch) = arriving(100);
        arriving.lead = 30;
        let (starving, stop) = (Arc::new(Starving::default()), Arc::default());
        let playing = Wait::default();
        playing.play(Arc::clone(&starving), Arc::clone(&stop));
        std::thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            let read = scope.spawn(|| arriving.read_at(&mut [0; 64], 10, &playing));
            while !starving.waits() {
                std::thread::yield_now();
            }
            arriving.arrived(10..39);
            assert!(!read.is_finished());
            arriving.arrived(39..40);
            assert_eq!(read.join().unwrap().unwrap(), 30);
            starving.fed();
            // At the end there is no more to wait for.
            let read = scope.spawn(|| arriving.read_at(&mut [0; 64], 90, &playing));
            while !starving.waits() {
                std::thread::yield_now();
            }
            arriving.arrived(90..100);
            assert_eq!(read.join().unwrap().unwrap(), 10);
        });
    }

    #[test]
    fn cut_off_requires_starvation_from_the_same_wait() {
        let (mut arriving, _scratch) = arriving(200);
        arriving.lead = 64;
        arriving.arrived(0..10);
        let (starving, stop) = (Arc::new(Starving::default()), Arc::default());
        let playing = Wait::default();
        playing.play(Arc::clone(&starving), Arc::clone(&stop));

        // Wait 1: output has drained all 1,152 frames from the initial burst.
        starving.note_written(1_152);
        starving.set_taken(1_152);
        std::thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            let wait1 = scope.spawn(|| arriving.read_at(&mut [0; 64], 10, &playing));
            while !starving.waits() {
                std::thread::yield_now();
            }
            assert!(starving.is_starved());
            assert_eq!(starving.cut_off(), None);

            // Partial arrival below lead (32 < 64): decoder stays in wait 1.
            arriving.arrived(10..42);
            assert!(!wait1.is_finished());
            assert!(starving.is_starved());

            // Hub cuts off: wait 1 releases the partial arrival, the decoder
            // commits another 1,152 frames, and blocks in wait 2 with the
            // cut-off reason while those frames remain unread in the ring.
            arriving.cut_off("the hub has gone".to_owned());
            assert_eq!(wait1.join().unwrap().unwrap(), 32);
            starving.note_written(1_152);
            starving.fed();
            let wait2 = scope.spawn(|| arriving.read_at(&mut [0; 64], 42, &playing));
            while !arriving.waits_for_bytes(1) {
                std::thread::yield_now();
            }

            // Wait 2's cut-off reason must not be reported while wait 2's
            // frames have not been taken by the output callback.
            assert!(!starving.is_starved());
            assert_eq!(starving.cut_off(), None);

            // Once the callback drains the second 1,152 frames, the reason is
            // visible.
            starving.set_taken(2_304);
            assert_eq!(starving.cut_off().as_deref(), Some("the hub has gone"));

            stop.store(true, Ordering::SeqCst);
            arriving.came.notify_all();
            assert!(wait2.join().unwrap().is_err());
        });
    }

    #[test]
    fn cut_off_does_not_check_starvation_before_the_reason_lock() {
        // Hold `cut_off` across a wait-1 -> wait-2 transition so a reader
        // that checked `is_starved()` before taking `cut_off` passes on
        // wait 1's empty ring, blocks on the mutex, and then reads wait 2's
        // reason despite wait 2's unread frames. With `is_starved()` inside
        // the lock, the reader blocks before checking and always sees `None`.
        // (Checking `is_starved()` after releasing the lock has no blocking
        // seam without a production hook and is guarded by `cut_off()`'s doc.)
        let starving = Starving::default();
        let start = std::sync::Barrier::new(2);
        let done = std::sync::Barrier::new(2);
        let leaked = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut seen = None;
                for _ in 0..64 {
                    start.wait();
                    if seen.is_none() {
                        seen = starving.cut_off();
                    }
                    done.wait();
                }
                seen
            });
            for _ in 0..64 {
                starving.note_written(100);
                starving.set_taken(starving.written.load(Ordering::SeqCst));
                starving.starves(None);

                let mut guard = starving.cut_off.lock().unwrap();
                start.wait();
                // Yield so a reader checking `is_starved()` before taking the
                // lock reaches `cut_off.lock()` before wait 2 updates the ring.
                // Correct code never depends on this yield to pass.
                for _ in 0..32 {
                    std::thread::yield_now();
                }
                starving.fed();
                starving.note_written(100);
                starving.waits.store(true, Ordering::SeqCst);
                *guard = Some("the hub has gone".to_owned());
                drop(guard);

                done.wait();
            }
            reader.join().unwrap()
        });
        assert_eq!(
            leaked, None,
            "cut_off() paired an earlier wait's starvation with a later wait's reason"
        );
    }

    #[test]
    fn next_returns_error_when_mutex_is_poisoned() {
        let (arriving, _scratch) = arriving(100);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = arriving.state.lock().unwrap();
            panic!("poison arriving mutex");
        }));
        assert!(arriving.next().is_err());
    }
}
