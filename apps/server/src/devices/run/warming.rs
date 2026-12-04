//! Encodes ahead of a sync's writer. The queue stays in plan order while
//! the worker budget can change at each copy window.

use std::collections::{HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use ritornel_engine::JobCancel;
use ritornel_engine::sync::Speed;
use ritornel_engine::transcode::{EncodeItem, SYNC_WINDOW};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::super::{lock, plan};
use crate::dispatch::{InFlightGuard, Transcodes};

#[derive(Clone, Copy)]
pub(super) struct WarmWork {
    pub(super) bytes: u64,
    pub(super) encode_ms: u64,
}

fn warm_workers(
    pool_workers: NonZeroUsize,
    write_bps: u64,
    upcoming: impl Iterator<Item = WarmWork>,
) -> NonZeroUsize {
    let speed = Speed {
        write_bps,
        encode_rate: plan::ENCODE_RATE,
    };
    let (mut bytes, mut files, mut encode_ms) = (0_u64, 0_u64, 0_u128);
    for file in upcoming.take(pool_workers.get().saturating_mul(2)) {
        bytes = bytes.saturating_add(file.bytes);
        files += 1;
        encode_ms += u128::from(file.encode_ms);
    }
    let copy_ms = speed.copy_ms(bytes, files).max(1);
    let worker_ms = encode_ms as f64 / speed.encode_rate;
    let needed = (worker_ms / copy_ms as f64).ceil() as usize;
    NonZeroUsize::new(needed)
        .unwrap_or(NonZeroUsize::MIN)
        .min(pool_workers)
}

pub(super) fn lookahead(limit: usize) -> usize {
    (SYNC_WINDOW * 2).saturating_add(limit.saturating_mul(2))
}

pub(super) struct Warming<T> {
    task: JoinHandle<()>,
    items: mpsc::UnboundedSender<(u64, T)>,
    budget: watch::Sender<usize>,
    queued_through: Option<u64>,
    // Once the end of the plan has been seen, even a long passthrough tail
    // needs no further scans for uncached files.
    all_queued: bool,
    pending: Arc<Mutex<HashSet<u64>>>,
}

impl Warming<EncodeItem> {
    pub(super) fn for_run(
        runtime: &Handle,
        transcodes: &Transcodes,
        cancel: JobCancel,
        guard: InFlightGuard,
    ) -> Self {
        let pool = transcodes.pool.clone();
        let stopping = cancel.clone();
        Self::start(
            runtime,
            Some(guard),
            move || stopping.stopped().is_some(),
            move |item| {
                let pool = pool.clone();
                let cancel = cancel.clone();
                async move {
                    // Preparation reports any individual encode failure.
                    let _ = pool
                        .encode_batch_limited(vec![item], NonZeroUsize::MIN, &cancel, |_, _| {})
                        .await;
                }
            },
        )
    }
}

impl<T: Send + 'static> Warming<T> {
    fn start<F: Future<Output = ()> + Send + 'static>(
        runtime: &Handle,
        guard: Option<InFlightGuard>,
        stopped: impl Fn() -> bool + Send + 'static,
        encode: impl Fn(T) -> F + Send + 'static,
    ) -> Self {
        let (items, mut rx) = mpsc::unbounded_channel();
        let (budget, mut limit) = watch::channel(1);
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let in_progress = pending.clone();
        let task = runtime.spawn(async move {
            let _guard = guard;
            // Rebind after `_guard` so any captured `Arc<TranscodePool>` drops
            // before releasing the server's in-flight shutdown drain.
            let encode = encode;
            let mut queue = VecDeque::new();
            let mut running = JoinSet::new();
            let mut receiving = true;
            while !stopped() && limit.has_changed().is_ok() {
                while running.len() < *limit.borrow() {
                    let Some((ordinal, item)) = queue.pop_front() else {
                        break;
                    };
                    let work = encode(item);
                    running.spawn(async move {
                        work.await;
                        ordinal
                    });
                }
                if !receiving && running.is_empty() {
                    break;
                }
                tokio::select! {
                    result = running.join_next(), if !running.is_empty() => {
                        match result {
                            Some(Ok(ordinal)) => { lock(&in_progress).remove(&ordinal); }
                            Some(Err(error)) => {
                                tracing::warn!(%error, "a sync warmer task failed");
                                break;
                            }
                            None => break,
                        }
                    }
                    item = rx.recv(), if receiving => match item {
                        Some(item) => queue.push_back(item),
                        None => receiving = false,
                    },
                    changed = limit.changed() => {
                        if changed.is_err() { break; }
                    }
                }
            }
            rx.close();
            running.shutdown().await;
            lock(&in_progress).clear();
        });
        Self {
            task,
            items,
            budget,
            queued_through: None,
            all_queued: false,
            pending,
        }
    }

    pub(super) fn base_limit(
        &self,
        pool_workers: NonZeroUsize,
        write_bps: u64,
        upcoming: impl Iterator<Item = (u64, WarmWork)>,
    ) -> NonZeroUsize {
        let pending = lock(&self.pending);
        warm_workers(
            pool_workers,
            write_bps,
            upcoming.map(|(ordinal, mut file)| {
                if Some(ordinal) <= self.queued_through && !pending.contains(&ordinal) {
                    file.encode_ms = 0;
                }
                file
            }),
        )
    }

    pub(super) fn set_budget(&self, limit: usize) {
        if *self.budget.borrow() != limit {
            self.budget.send_replace(limit);
        }
    }

    pub(super) fn waiting_for(&self, mut ordinals: impl Iterator<Item = u64>) -> bool {
        let pending = lock(&self.pending);
        ordinals.any(|ordinal| pending.contains(&ordinal))
    }

    /// The first `depth` uncached tracks include any still ahead of the
    /// writer from the last window. Only newly reached ordinals need a recipe.
    pub(super) fn fill<A>(
        &mut self,
        depth: usize,
        mut uncached: impl Iterator<Item = (u64, A)>,
        mut recipe: impl FnMut(A) -> Option<T>,
    ) {
        if self.all_queued {
            return;
        }
        let mut covered = 0;
        while covered < depth {
            let Some((ordinal, action)) = uncached.next() else {
                self.all_queued = true;
                break;
            };
            if Some(ordinal) > self.queued_through {
                let Some(item) = recipe(action) else { continue };
                lock(&self.pending).insert(ordinal);
                if self.items.send((ordinal, item)).is_err() {
                    lock(&self.pending).remove(&ordinal);
                    break;
                }
                self.queued_through = Some(ordinal);
            }
            covered += 1;
        }
    }

    /// Closing the budget also stops the task if the run unwinds. On a normal
    /// exit wait until the outstanding requests have been withdrawn.
    pub(super) async fn stop(self) {
        drop(self.budget);
        drop(self.items);
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;

    // Four minutes at MP3 V0's nominal 245 kbps.
    const MP3: WarmWork = WarmWork {
        bytes: 7_350_000,
        encode_ms: 240_000,
    };
    const POOL: NonZeroUsize = NonZeroUsize::new(16).unwrap();

    #[test]
    fn warm_workers_follow_device_write_speed() {
        for (bps, workers) in [
            (1_000_000, 1),
            (5_000_000, 4),
            (80_000_000, 16),
            (200_000_000, 16),
        ] {
            assert_eq!(
                warm_workers(POOL, bps, std::iter::repeat(MP3)).get(),
                workers
            );
        }
        let larger_pool = NonZeroUsize::new(32).unwrap();
        assert_eq!(
            warm_workers(larger_pool, 200_000_000, std::iter::repeat(MP3)),
            larger_pool
        );
    }

    #[test]
    fn cached_tracks_still_take_time_to_write() {
        let mixed = [
            MP3,
            WarmWork {
                encode_ms: 0,
                ..MP3
            },
        ]
        .into_iter()
        .cycle();
        assert_eq!(warm_workers(POOL, 5_000_000, mixed).get(), 2);
    }

    #[test]
    fn larger_files_give_each_worker_more_time_to_encode() {
        let flac_cd = WarmWork {
            bytes: 30_625_000,
            ..MP3
        };
        assert_eq!(
            warm_workers(POOL, 5_000_000, std::iter::repeat(flac_cd)).get(),
            1
        );
    }

    #[test]
    fn warm_workers_stay_in_range_at_the_extremes() {
        let empty = WarmWork {
            bytes: 0,
            encode_ms: 0,
        };
        let huge = WarmWork {
            bytes: u64::MAX,
            encode_ms: u64::MAX,
        };
        for (bps, files, workers) in [
            (0, vec![MP3], 1),
            (u64::MAX, vec![], 1),
            (u64::MAX, vec![empty], 1),
            (1, vec![huge; 32], 1),
            (u64::MAX, vec![WarmWork { bytes: 0, ..huge }], 16),
        ] {
            assert_eq!(warm_workers(POOL, bps, files.into_iter()).get(), workers);
        }
    }

    type Started = mpsc::UnboundedReceiver<(u64, oneshot::Sender<()>)>;

    fn held_encodes() -> (Warming<u64>, Started) {
        let (started, rx) = mpsc::unbounded_channel();
        let warmer = Warming::start(
            &Handle::current(),
            None,
            || false,
            move |ordinal| {
                let (finish, wait) = oneshot::channel();
                let started = started.clone();
                async move {
                    started.send((ordinal, finish)).unwrap();
                    let _ = wait.await;
                }
            },
        );
        (warmer, rx)
    }

    async fn started(rx: &mut Started, expected: u64) -> oneshot::Sender<()> {
        let (ordinal, finish) = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect("the next encode never started")
            .unwrap();
        assert_eq!(ordinal, expected);
        finish
    }

    // On the paused current-thread runtime the deadline advances only once
    // every runnable task has had a chance to admit the next queued encode.
    async fn no_slot(rx: &mut Started) {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .is_err(),
            "an encode started with all budgeted slots held"
        );
    }

    fn tracks(from: u64) -> impl Iterator<Item = (u64, u64)> {
        (from..20).map(|n| (n, n))
    }

    #[tokio::test(start_paused = true)]
    async fn one_worker_encodes_past_the_copy_window_and_survives_a_top_up() {
        let (mut warmer, mut rx) = held_encodes();
        let depth = lookahead(1);
        assert_eq!(depth, 8);
        warmer.fill(depth, tracks(0), Some);
        for first_window in 0..SYNC_WINDOW as u64 {
            started(&mut rx, first_window).await.send(()).unwrap();
        }
        // The writer still has the first window. It hasn't called fill again.
        let next = SYNC_WINDOW as u64;
        let held = started(&mut rx, next).await;
        assert!(!warmer.waiting_for(0..next));
        assert!(warmer.waiting_for(std::iter::once(next)));
        let mut added = Vec::new();
        warmer.fill(depth, tracks(next), |n| {
            added.push(n);
            Some(n)
        });
        assert_eq!(
            added,
            (depth as u64..depth as u64 + next).collect::<Vec<_>>()
        );
        held.send(())
            .expect("topping up cancelled the active encode");
        let held = started(&mut rx, next + 1).await;
        warmer.stop().await;
        assert!(
            held.send(()).is_err(),
            "stopped warmer still owns an encode"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn raising_the_budget_admits_an_encode_while_the_first_is_held() {
        let (mut warmer, mut rx) = held_encodes();
        warmer.fill(lookahead(1), tracks(0), Some);
        let first = started(&mut rx, 0).await;
        no_slot(&mut rx).await;
        warmer.set_budget(2);
        let second = started(&mut rx, 1).await;
        assert!(warmer.waiting_for(std::iter::once(0)));
        warmer.set_budget(1);
        first
            .send(())
            .expect("raising the budget restarted the first encode");
        no_slot(&mut rx).await;
        second
            .send(())
            .expect("lowering the budget cancelled an encode");
        started(&mut rx, 2).await;
        warmer.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn completed_encodes_only_contribute_copy_time_to_the_next_estimate() {
        let (mut warmer, mut rx) = held_encodes();
        warmer.fill(2, tracks(0), Some);
        started(&mut rx, 0).await.send(()).unwrap();
        let _hold = started(&mut rx, 1).await;
        let sample = (0..2).map(|n| (n, MP3));
        assert_eq!(warmer.base_limit(POOL, 5_000_000, sample).get(), 2);
        let unsent = (2..4).map(|n| (n, MP3));
        assert_eq!(warmer.base_limit(POOL, 5_000_000, unsent).get(), 4);
        warmer.stop().await;
    }

    #[tokio::test]
    async fn dropping_warmer_without_stop_releases_captured_state_before_in_flight_guard() {
        let (core, _scratch) = crate::testing::core();
        let held = Arc::new(());
        let captured = Arc::clone(&held);
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let mut warmer = Warming::start(
            &Handle::current(),
            Some(core.enter_in_flight()),
            || false,
            move |ordinal: u64| {
                let held = Arc::clone(&captured);
                let started_tx = started_tx.clone();
                async move {
                    let _held = held;
                    let (_tx, rx) = oneshot::channel::<()>();
                    let _ = started_tx.send(ordinal);
                    let _ = rx.await;
                }
            },
        );
        warmer.fill(1, tracks(0), Some);
        assert_eq!(started_rx.recv().await, Some(0));
        assert!(Arc::strong_count(&held) > 1);

        // Simulate a sync worker unwinding without calling `warmer.stop()`.
        drop(warmer);
        core.wait_in_flight().await;
        assert_eq!(Arc::strong_count(&held), 1);
    }
}
