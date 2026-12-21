//! Media: the token a page reads covers with, and the threads that make
//! covers. See "Media" in docs/internals/contract.md.
//!
//! A media token is 32 random bytes, written as 64 hex digits, made for one
//! session the first time it asks and the same for as long as that session
//! lasts. It opens `GET` and `HEAD /v1/images/…` and no other route, it is never
//! the session token or a ticket, and like those it is in no file, no database
//! and no log line. It ends with its session.
//!
//! A cover the cache does not have is made on a [`CoverPool`] thread: never
//! on an async worker, since finding its source reads the database and
//! making it reads a file, decodes and scales. The pool takes the newest
//! request first, because the cover a person scrolled to last is the one
//! they are looking at, and drops a request whose client has gone before
//! it starts.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use ritornel_contract::Id;
use ritornel_engine::Entropy;
use subtle::ConstantTimeEq;
use tracing::warn;

use crate::Error;

/// The media tokens the sessions of a running server hold.
#[derive(Default)]
pub(crate) struct MediaTokens {
    by_session: Mutex<HashMap<u64, [u8; 32]>>,
}

impl std::fmt::Debug for MediaTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MediaTokens")
    }
}

impl MediaTokens {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, [u8; 32]>> {
        // Nothing done under this lock can leave the map half changed.
        self.by_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The token of `session`, made the first time it is asked for.
    pub(crate) fn of(&self, session: u64, entropy: &dyn Entropy) -> Result<String, Error> {
        let mut tokens = self.lock();
        let secret = match tokens.get(&session) {
            Some(secret) => *secret,
            None => {
                let mut secret = [0; 32];
                entropy.fill(&mut secret)?;
                tokens.insert(session, secret);
                secret
            }
        };
        Ok(secret.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// Whether `presented` is a token some session holds. Every token held
    /// is compared, each in the same time wherever the two first differ.
    pub(crate) fn accepts(&self, presented: &str) -> bool {
        let Some(presented) = secret_of(presented) else {
            return false;
        };
        let mut found = false;
        for secret in self.lock().values() {
            found |= bool::from(secret.ct_eq(&presented));
        }
        found
    }

    /// Ends the token of a session that has closed.
    pub(crate) fn revoke(&self, session: u64) {
        self.lock().remove(&session);
    }
}

/// The 32 bytes written as `text`, if it is 64 hex digits.
pub(crate) fn secret_of(text: &str) -> Option<[u8; 32]> {
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let mut secret = [0; 32];
    for (byte, pair) in secret.iter_mut().zip(text.chunks(2)) {
        let digit = |character: u8| match character {
            b'0'..=b'9' => Some(character - b'0'),
            b'a'..=b'f' => Some(character - b'a' + 10),
            _ => None,
        };
        let [high, low] = pair else { return None };
        *byte = (digit(*high)? << 4) | digit(*low)?;
    }
    Some(secret)
}

/// One request for a cover, waiting for a thread.
struct Job {
    id: u64,
    work: Box<dyn FnOnce() + Send>,
}

/// One low-priority background colour-fill job, waiting for a thread.
struct BackfillJob {
    id: u64,
    art: Id,
    work: Box<dyn FnOnce() + Send>,
}

/// The most colours that wait to be worked out. What is asked for past it
/// is not queued: the next read of its page asks again.
const COLORS_WAITING: usize = 64;

#[derive(Default)]
struct Queue {
    /// Newest last: a thread takes from the end.
    waiting: Vec<Job>,
    next_id: u64,
    /// The colours to work out, oldest first, each by the picture it is of.
    /// No one waits for one, so one is taken only when no request waits.
    colors: VecDeque<(Id, Box<dyn FnOnce() + Send>)>,
    /// One low-priority background colour fill item, taken only when neither a
    /// cover request nor an on-demand page colour waits.
    backfill: Option<BackfillJob>,
    /// The colour a thread is working out. There is one at a time, which
    /// leaves the other threads to requests.
    coloring: Option<Id>,
    stopping: bool,
}

impl Queue {
    /// Takes the next work: the newest request that is still wanted, or else
    /// the oldest on-demand colour, or else the background colour fill, unless
    /// a colour is already being worked out. Cancelled items have already been
    /// removed.
    fn take(&mut self) -> Option<Box<dyn FnOnce() + Send>> {
        if let Some(job) = self.waiting.pop() {
            return Some(job.work);
        }
        if self.coloring.is_some() {
            return None;
        }
        if let Some((art, work)) = self.colors.pop_front() {
            self.coloring = Some(art);
            return Some(work);
        }
        let job = self.backfill.take()?;
        self.coloring = Some(job.art);
        Some(job.work)
    }
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stop(&self) {
        let mut queue = self.lock();
        queue.stopping = true;
        // A closure can own another request guard. Drop it outside the queue lock.
        let _waiting = std::mem::take(&mut queue.waiting);
        let _colors = std::mem::take(&mut queue.colors);
        let _backfill = queue.backfill.take();
        drop(queue);
        self.ready.notify_all();
    }
}

/// Threads that make covers, newest request first, and work out colours
/// when no request waits.
pub(crate) struct CoverPool {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for CoverPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CoverPool")
    }
}

/// Removes a waiting request when its client goes away.
pub(crate) struct CancelOnDrop {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let mut queue = self.shared.lock();
        if let Some(index) = queue.waiting.iter().position(|job| job.id == self.id) {
            let job = queue.waiting.remove(index);
            drop(queue);
            drop(job);
        }
    }
}

/// Removes a queued background colour fill if it has not started yet.
pub(crate) struct CancelBackfillOnDrop {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for CancelBackfillOnDrop {
    fn drop(&mut self) {
        let mut queue = self.shared.lock();
        if queue.backfill.as_ref().is_some_and(|job| job.id == self.id) {
            let job = queue.backfill.take();
            drop(queue);
            drop(job);
        }
    }
}

impl CoverPool {
    /// Starts `threads` threads.
    pub(crate) fn start(threads: usize) -> Self {
        let shared = Arc::new(Shared::default());
        let handles = (0..threads.max(1))
            .filter_map(|index| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("covers {index}"))
                    .spawn(move || work(&shared))
                    .ok()
            })
            .collect();
        Self {
            shared,
            threads: Mutex::new(handles),
        }
    }

    /// Queues `work`, newest first. The guard it returns drops the work if
    /// it is dropped before a thread has started on it.
    pub(crate) fn submit(&self, work: impl FnOnce() + Send + 'static) -> CancelOnDrop {
        let mut queue = self.shared.lock();
        let id = queue.next_id;
        queue.next_id = id.wrapping_add(1);
        if !queue.stopping {
            queue.waiting.push(Job {
                id,
                work: Box::new(work),
            });
        }
        drop(queue);
        self.shared.ready.notify_one();
        CancelOnDrop {
            shared: Arc::clone(&self.shared),
            id,
        }
    }

    /// Queues `work`, which works out the colour of `art` and keeps it, to
    /// be done when no request waits. It is not queued if that colour is
    /// queued or being worked out already, or if [`COLORS_WAITING`] are.
    pub(crate) fn submit_color(&self, art: Id, work: impl FnOnce() + Send + 'static) {
        let mut queue = self.shared.lock();
        let asked = queue.coloring == Some(art) || queue.colors.iter().any(|(has, _)| *has == art);
        if asked || queue.stopping || queue.colors.len() >= COLORS_WAITING {
            return;
        }
        queue.colors.push_back((art, Box::new(work)));
        drop(queue);
        self.shared.ready.notify_one();
    }

    /// Queues `work` for the background colour-fill pass at the lowest
    /// priority: taken only when no cover render request and no on-demand
    /// colour waits, and at most one colour runs at a time. Returns `None` if
    /// the pool is stopping or an on-demand colour for `art` is already
    /// running or queued.
    pub(crate) fn submit_backfill_color(
        &self,
        art: Id,
        work: impl FnOnce() + Send + 'static,
    ) -> Option<CancelBackfillOnDrop> {
        let mut queue = self.shared.lock();
        let asked = queue.coloring == Some(art) || queue.colors.iter().any(|(has, _)| *has == art);
        if asked || queue.stopping {
            return None;
        }
        let id = queue.next_id;
        queue.next_id = id.wrapping_add(1);
        let replaced = queue.backfill.replace(BackfillJob {
            id,
            art,
            work: Box::new(work),
        });
        drop(queue);
        drop(replaced);
        self.shared.ready.notify_one();
        Some(CancelBackfillOnDrop {
            shared: Arc::clone(&self.shared),
            id,
        })
    }

    /// Stops taking work, drops what is waiting, and waits for what is in
    /// hand to finish.
    pub(crate) fn stop(&self) {
        self.shared.stop();
        let threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for thread in threads {
            let _ = thread.join();
        }
    }
}

impl Drop for CoverPool {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// One thread's loop: the next work there is, until the pool stops.
fn work(shared: &Shared) {
    loop {
        let (work, color) = {
            let mut queue = shared.lock();
            loop {
                if queue.stopping {
                    return;
                }
                let coloring = queue.coloring;
                if let Some(work) = queue.take() {
                    break (work, queue.coloring != coloring);
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        // A cover a decoder panics on is not made, and its request is
        // answered as failed when its work is dropped. The thread goes on
        // to the next, so that the pool does not shrink one panic at a time
        // until no cover is ever made.
        if std::panic::catch_unwind(AssertUnwindSafe(work)).is_err() {
            warn!("making a cover panicked");
        }
        // Panicked or not, the next colour may be taken, by this thread or
        // by one that waits while this one takes a request.
        if color {
            shared.lock().coloring = None;
            shared.ready.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use ritornel_engine::OsEntropy;

    use super::*;

    #[test]
    fn a_token_is_the_same_for_its_session_accepted_while_it_lasts_and_no_other_is() {
        let tokens = MediaTokens::default();
        let entropy = OsEntropy;
        let first = tokens.of(1, &entropy).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(tokens.of(1, &entropy).unwrap(), first);
        let second = tokens.of(2, &entropy).unwrap();
        assert_ne!(first, second);
        assert!(tokens.accepts(&first) && tokens.accepts(&second));
        assert!(!tokens.accepts(&"0".repeat(64)));
        assert!(!tokens.accepts(&first.to_uppercase()));
        assert!(!tokens.accepts(""));
        tokens.revoke(1);
        assert!(!tokens.accepts(&first));
        assert!(tokens.accepts(&second));
    }

    #[test]
    fn the_newest_request_is_made_first_and_one_whose_client_left_is_not_made() {
        let pool = CoverPool::start(1);
        let (done, order) = mpsc::channel();
        // Holds the one thread until every request is queued.
        let (release, held) = mpsc::channel::<()>();
        let (took, taken) = mpsc::channel();
        let _busy = pool.submit(move || {
            took.send(()).unwrap();
            let _ = held.recv();
        });
        taken.recv_timeout(Duration::from_secs(60)).unwrap();
        let mut guards = Vec::new();
        for name in ["oldest", "middle", "left", "newest"] {
            let done = done.clone();
            guards.push((name, pool.submit(move || done.send(name).unwrap())));
        }
        // The client of one went away.
        guards.retain(|(name, _)| *name != "left");
        assert_eq!(pool.shared.lock().waiting.len(), 3);
        release.send(()).unwrap();
        let made: Vec<_> = (0..3)
            .map(|_| order.recv_timeout(Duration::from_secs(60)).unwrap())
            .collect();
        assert_eq!(made, ["newest", "middle", "oldest"]);
        // The one whose client left was not made: by now it would have been.
        assert!(order.recv_timeout(Duration::from_millis(50)).is_err());
        pool.stop();
    }

    #[test]
    fn a_request_that_panics_leaves_its_thread_to_make_the_next() {
        let pool = CoverPool::start(1);
        // Holds the one thread until both are queued. The newest is made
        // first: the one that panics.
        let (release, held) = mpsc::channel::<()>();
        let (took, taken) = mpsc::channel();
        let _busy = pool.submit(move || {
            took.send(()).unwrap();
            let _ = held.recv();
        });
        taken.recv_timeout(Duration::from_secs(60)).unwrap();
        let (done, made) = mpsc::channel();
        let _second = pool.submit(move || done.send(()).unwrap());
        let _first = pool.submit(|| panic!("a cover that cannot be made"));
        release.send(()).unwrap();
        assert_eq!(made.recv_timeout(Duration::from_secs(60)), Ok(()));
        pool.stop();
    }

    #[test]
    fn a_colour_is_worked_out_once_at_a_time_and_after_every_request() {
        let wait = Duration::from_secs(60);
        let pool = CoverPool::start(2);
        let art = |byte: u8| Id::from_bytes([byte; 16]);
        let (done, order) = mpsc::channel();
        // Holds both threads: one on a request, one on a colour.
        let (took, taken) = mpsc::channel();
        let hold = || {
            let (release, held) = mpsc::channel::<()>();
            let took = took.clone();
            let work = move || {
                took.send(()).unwrap();
                let _ = held.recv();
            };
            (release, work)
        };
        let (free_color, color) = hold();
        pool.submit_color(art(1), color);
        taken.recv_timeout(wait).unwrap();
        let (free_request, request) = hold();
        let _busy = pool.submit(request);
        taken.recv_timeout(wait).unwrap();

        let ask = |byte: u8| {
            let done = done.clone();
            pool.submit_color(art(byte), move || {
                done.send(format!("colour {byte}")).unwrap()
            });
        };
        // The one being worked out, and one queued twice: each is once.
        ask(1);
        ask(2);
        ask(2);
        let request = done.clone();
        let _wanted = pool.submit(move || request.send("request".to_owned()).unwrap());
        // The thread let go takes the request, and no second colour while
        // the first is in hand.
        free_request.send(()).unwrap();
        assert_eq!(order.recv_timeout(wait).unwrap(), "request");
        assert_eq!(pool.shared.lock().coloring, Some(art(1)));
        assert_eq!(pool.shared.lock().colors.len(), 1);
        free_color.send(()).unwrap();
        assert_eq!(order.recv_timeout(wait).unwrap(), "colour 2");

        // One that panics lets the next go, and may be asked for again.
        pool.submit_color(art(3), || panic!("a picture that cannot be decoded"));
        ask(4);
        assert_eq!(order.recv_timeout(wait).unwrap(), "colour 4");
        ask(3);
        assert_eq!(order.recv_timeout(wait).unwrap(), "colour 3");
        pool.stop();
        assert!(order.try_recv().is_err(), "none was worked out twice");
    }

    #[test]
    fn the_colours_that_wait_are_bounded_and_dropped_when_the_pool_stops() {
        let pool = CoverPool::start(1);
        let (release, held) = mpsc::channel::<()>();
        let (took, taken) = mpsc::channel();
        let _busy = pool.submit(move || {
            took.send(()).unwrap();
            let _ = held.recv();
        });
        taken.recv_timeout(Duration::from_secs(60)).unwrap();
        for n in 0..2 * COLORS_WAITING {
            let byte = u8::try_from(n).unwrap();
            pool.submit_color(Id::from_bytes([byte; 16]), || ());
        }
        assert_eq!(pool.shared.lock().colors.len(), COLORS_WAITING);
        let shared = Arc::clone(&pool.shared);
        release.send(()).unwrap();
        pool.stop();
        assert!(shared.lock().colors.is_empty());
        pool.submit_color(Id::from_bytes([9; 16]), || ());
        assert!(shared.lock().colors.is_empty(), "a stopped pool takes none");
    }

    #[test]
    fn backfill_runs_after_requests_and_page_colours_and_cancels_on_drop() {
        let wait = Duration::from_secs(60);
        let pool = CoverPool::start(1);
        let art = |byte: u8| Id::from_bytes([byte; 16]);
        let (done, order) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let (took, taken) = mpsc::channel();
        let _busy = pool.submit(move || {
            took.send(()).unwrap();
            let _ = held.recv();
        });
        taken.recv_timeout(wait).unwrap();

        // Queue a backfill item, a page colour, and a cover render request.
        let bf = done.clone();
        let _keep = pool
            .submit_backfill_color(art(1), move || bf.send("backfill").unwrap())
            .expect("queued");
        let page = done.clone();
        pool.submit_color(art(2), move || page.send("page").unwrap());
        let req = done.clone();
        let _req = pool.submit(move || req.send("request").unwrap());
        // Submitting backfill for an art already queued as a page colour is skipped.
        assert!(pool.submit_backfill_color(art(2), || ()).is_none());

        release.send(()).unwrap();
        let ran: Vec<_> = (0..3).map(|_| order.recv_timeout(wait).unwrap()).collect();
        assert_eq!(ran, ["request", "page", "backfill"]);

        // Dropping the cancel guard before the backfill starts drops the work.
        let (release2, held2) = mpsc::channel::<()>();
        let (took2, taken2) = mpsc::channel();
        let _busy2 = pool.submit(move || {
            took2.send(()).unwrap();
            let _ = held2.recv();
        });
        taken2.recv_timeout(wait).unwrap();
        let cancelled = pool
            .submit_backfill_color(art(3), move || done.send("dropped").unwrap())
            .expect("queued");
        drop(cancelled);
        assert!(pool.shared.lock().backfill.is_none());
        release2.send(()).unwrap();
        pool.stop();
        assert!(order.try_recv().is_err());
    }
}
