//! Only admitted work reaches the threads. A queued pin release needs no
//! admission, so dropping a batch never waits on the filesystem or database.
//!
//! Admission uses two priority lanes: [`Priority::Interactive`] waiters are
//! admitted ahead of queued [`Priority::Background`] waiters, while strictly
//! respecting the configured worker ceiling.

use super::{CancelOnDrop, KeyWork};
use crate::Priority;
use ritornel_store::Error;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

type Task = Box<dyn FnOnce() + Send>;

struct Waiter {
    key: Option<blake3::Hash>,
    tx: oneshot::Sender<WorkerPermit>,
}

struct LaneState {
    in_flight: usize,
    limit: usize,
    interactive: VecDeque<Waiter>,
    background: VecDeque<Waiter>,
}

struct Lanes(Arc<Mutex<LaneState>>);

struct WorkerPermit {
    lanes: Arc<Mutex<LaneState>>,
    armed: bool,
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(mut state) = self.lanes.lock() else {
            return;
        };
        while let Some(waiter) = state
            .interactive
            .pop_front()
            .or_else(|| state.background.pop_front())
        {
            let next = WorkerPermit {
                lanes: self.lanes.clone(),
                armed: true,
            };
            match waiter.tx.send(next) {
                Ok(()) => return,
                Err(mut returned) => returned.armed = false,
            }
        }
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}

impl Lanes {
    fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new(LaneState {
            in_flight: 0,
            limit,
            interactive: VecDeque::new(),
            background: VecDeque::new(),
        })))
    }

    async fn acquire(
        &self,
        key: Option<&KeyWork>,
        priority: Priority,
    ) -> Result<WorkerPermit, Error> {
        let rx = {
            let mut state = self
                .0
                .lock()
                .map_err(|_| Error::Io(io::Error::other("transcode lanes lock poisoned")))?;
            if state.in_flight < state.limit {
                state.in_flight += 1;
                return Ok(WorkerPermit {
                    lanes: self.0.clone(),
                    armed: true,
                });
            }
            // Read the flight's interactive flag under the same lock `promote`
            // acquires so a concurrent promotion can never be missed.
            let effective = key.map_or(priority, |k| k.priority(priority));
            let queue = match effective {
                Priority::Interactive => &mut state.interactive,
                Priority::Background => &mut state.background,
            };
            queue.retain(|waiter| !waiter.tx.is_closed());
            let (tx, rx) = oneshot::channel();
            queue.push_back(Waiter {
                key: key.map(|k| k.key),
                tx,
            });
            rx
        };
        rx.await
            .map_err(|_| Error::Io(io::Error::other("transcode pool is closed")))
    }

    fn in_flight(&self) -> usize {
        self.0.lock().map_or(0, |state| state.in_flight)
    }

    fn promote(&self, key: blake3::Hash) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        let prev = std::mem::take(&mut state.background);
        for waiter in prev {
            if waiter.tx.is_closed() {
                continue;
            }
            if waiter.key == Some(key) {
                state.interactive.push_back(waiter);
            } else {
                state.background.push_back(waiter);
            }
        }
    }
}

pub(super) struct Workers {
    send: mpsc::Sender<Task>,
    receive: Arc<Mutex<mpsc::Receiver<Task>>>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    lanes: Lanes,
    name: &'static str,
}

/// The pool drops its sender first. Threads drain outstanding work and pin
/// releases before the server closes its store or unlocks its data directory.
pub(super) struct JoinWorkers(Arc<Mutex<Vec<JoinHandle<()>>>>);

impl Drop for JoinWorkers {
    #[expect(
        clippy::disallowed_methods,
        reason = "shutdown must join all spawned workers before closing the store"
    )]
    fn drop(&mut self) {
        let mut threads = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for thread in threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Workers {
    #[expect(
        clippy::disallowed_methods,
        reason = "admission is bounded by Lanes permits; pin releases must never block"
    )]
    pub(super) fn new(limit: usize, name: &'static str) -> (Self, JoinWorkers) {
        let (send, receive) = mpsc::channel();
        let threads = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                send,
                receive: Arc::new(Mutex::new(receive)),
                threads: threads.clone(),
                lanes: Lanes::new(limit),
                name,
            },
            JoinWorkers(threads),
        )
    }

    pub(super) fn release(&self, work: impl FnOnce() + Send + 'static) {
        let _ = self.send.send(Box::new(work));
    }

    /// Moves any queued background waiter for `key` into the interactive lane.
    pub(super) fn promote(&self, key: blake3::Hash) {
        self.lanes.promote(key);
    }

    #[cfg(test)]
    pub(super) fn queued(&self) -> (usize, usize) {
        self.lanes.0.lock().map_or((0, 0), |state| {
            (state.interactive.len(), state.background.len())
        })
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        key: Option<Arc<KeyWork>>,
        priority: Priority,
        work: impl FnOnce(&std::sync::atomic::AtomicBool) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        // A replacement flight waits for an abandoned encoder to unwind
        // before it takes a worker. Distinct keys never share this lock.
        let key_guard = match &key {
            Some(key) => Some(key.gate.clone().lock_owned().await),
            None => None,
        };
        let permit = self.lanes.acquire(key.as_deref(), priority).await?;
        {
            let mut threads = self
                .threads
                .lock()
                .map_err(|_| Error::Io(io::Error::other("transcode threads lock poisoned")))?;
            if threads.len() < self.lanes.in_flight() {
                let receive = self.receive.clone();
                threads.push(
                    thread::Builder::new()
                        .name(self.name.into())
                        .spawn(move || {
                            loop {
                                let task = {
                                    let Ok(guard) = receive.lock() else {
                                        break;
                                    };
                                    guard.recv()
                                };
                                let Ok(task) = task else { break };
                                // Dropping the reply reports a failed worker to every waiter.
                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                            }
                        })
                        .map_err(Error::Io)?,
                );
            }
        }
        let cancel = CancelOnDrop::default();
        let stopped = cancel.0.clone();
        let (reply, result) = oneshot::channel();
        self.send
            .send(Box::new(move || {
                let _held = (key, key_guard, permit);
                let outcome = super::super::check_cancel(&stopped)
                    .map_err(Error::Io)
                    .and_then(|()| work(&stopped));
                let _ = reply.send(outcome);
            }))
            .map_err(|_| Error::Io(io::Error::other("transcode pool is closed")))?;
        result
            .await
            .map_err(|_| Error::Io(io::Error::other("transcode task panicked")))?
    }
}
