//! Only admitted work reaches the threads. A queued pin release needs no
//! admission, so dropping a batch never waits on the filesystem or database.

use super::{CancelOnDrop, KeyWork};
use ritornel_store::Error;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use tokio::sync::{Semaphore, oneshot};

type Task = Box<dyn FnOnce() + Send>;

struct WorkerQueue {
    tasks: VecDeque<Task>,
    closed: bool,
}

pub(super) struct Workers {
    queue: Arc<Mutex<WorkerQueue>>,
    ready: Arc<Condvar>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    permits: Arc<Semaphore>,
    limit: usize,
    name: &'static str,
}

impl Drop for Workers {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.closed = true;
            self.ready.notify_all();
        }
    }
}

/// Closes the queue and joins threads so outstanding work and pin releases
/// drain before the server closes its store or unlocks its data directory.
pub(super) struct JoinWorkers {
    queue: Arc<Mutex<WorkerQueue>>,
    ready: Arc<Condvar>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Drop for JoinWorkers {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.closed = true;
            self.ready.notify_all();
        }
        let Ok(mut threads) = self.threads.lock() else {
            return;
        };
        for thread in threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Workers {
    pub(super) fn new(limit: usize, name: &'static str) -> (Self, JoinWorkers) {
        let queue = Arc::new(Mutex::new(WorkerQueue {
            tasks: VecDeque::new(),
            closed: false,
        }));
        let ready = Arc::new(Condvar::new());
        let threads = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                queue: queue.clone(),
                ready: ready.clone(),
                threads: threads.clone(),
                permits: Arc::new(Semaphore::new(limit)),
                limit,
                name,
            },
            JoinWorkers {
                queue,
                ready,
                threads,
            },
        )
    }

    pub(super) fn release(&self, work: impl FnOnce() + Send + 'static) {
        if let Ok(mut queue) = self.queue.lock()
            && !queue.closed
        {
            queue.tasks.push_back(Box::new(work));
            self.ready.notify_one();
        }
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        key: Option<Arc<KeyWork>>,
        work: impl FnOnce(&std::sync::atomic::AtomicBool) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        // A replacement flight waits for an abandoned encoder to unwind
        // before it takes a worker. Distinct keys never share this lock.
        let gate = match &key {
            Some(key) => Some(key.gate.clone().lock_owned().await),
            None => None,
        };
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Io(std::io::Error::other("transcode pool is closed")))?;
        {
            let mut threads = self
                .threads
                .lock()
                .map_err(|_| Error::Io(std::io::Error::other("transcode threads lock poisoned")))?;
            if threads.len() < self.limit - self.permits.available_permits() {
                let queue = self.queue.clone();
                let ready = self.ready.clone();
                threads.push(
                    thread::Builder::new()
                        .name(self.name.into())
                        .spawn(move || worker_loop(&queue, &ready))
                        .map_err(Error::Io)?,
                );
            }
        }
        let cancel = CancelOnDrop::default();
        let stopped = cancel.0.clone();
        let (reply, result) = oneshot::channel();
        {
            let mut queue = self
                .queue
                .lock()
                .map_err(|_| Error::Io(std::io::Error::other("transcode queue lock poisoned")))?;
            if queue.closed {
                return Err(Error::Io(std::io::Error::other("transcode pool is closed")));
            }
            queue.tasks.push_back(Box::new(move || {
                let _held = (key, gate, permit);
                let outcome = super::super::check_cancel(&stopped)
                    .map_err(Error::Io)
                    .and_then(|()| work(&stopped));
                let _ = reply.send(outcome);
            }));
            self.ready.notify_one();
        }
        result
            .await
            .map_err(|_| Error::Io(std::io::Error::other("transcode task panicked")))?
    }
}

fn worker_loop(queue: &Mutex<WorkerQueue>, ready: &Condvar) {
    loop {
        let task = {
            let Ok(mut guard) = queue.lock() else {
                return;
            };
            loop {
                if let Some(task) = guard.tasks.pop_front() {
                    break Some(task);
                }
                if guard.closed {
                    break None;
                }
                let Ok(next) = ready.wait(guard) else {
                    return;
                };
                guard = next;
            }
        };
        let Some(task) = task else { break };
        // Dropping the reply reports a failed worker to every waiter.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    }
}
