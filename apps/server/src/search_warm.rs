//! Background keep-warm loop for the in-memory History search index.
//!
//! A hub where nobody has searched never builds the index. Once at least one
//! listener has called `history.search`, committed writes that invalidate
//! search schedule one off-path rebuild after a short quiet window so bursts of
//! writes (imports, scans, rebuilds) coalesce into a single build. Keep-warm
//! lapses automatically after [`IDLE_LAPSE`] (30 minutes) without a search and
//! resumes on the next search. Builds run under a read-only WAL snapshot (never
//! holding a write lock), yield while a scan or history rebuild is running,
//! share the single-flight build lock with interactive `history.search`, and
//! cancel immediately via SQLite interrupt on server shutdown.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ritornel_engine::SearchWarmCancel;
use tokio::sync::Notify;
use tracing::debug;

use crate::dispatch::Core;

/// Quiet window after a search-invalidating commit before starting an off-path
/// search index rebuild.
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(250);

/// Duration with no `history.search` call after which background keep-warm
/// lapses until the next search restarts it.
pub(crate) const IDLE_LAPSE: Duration = Duration::from_secs(30 * 60);

/// Fallback poll interval while yielding to an active scan or history rebuild.
const YIELD_POLL: Duration = Duration::from_millis(250);

#[cfg(test)]
type WarmHook = Arc<dyn Fn() + Send + Sync>;

/// Shared trigger notifying the background keep-warm task after commits that
/// invalidate the History search index (and after scans finish).
pub(crate) struct SearchWarmer {
    dirty_gen: AtomicU64,
    notify: Notify,
    debounce_ms: AtomicU64,
    #[cfg(test)]
    test_now: std::sync::Mutex<Option<Instant>>,
    #[cfg(test)]
    before_build: std::sync::Mutex<Option<WarmHook>>,
    #[cfg(test)]
    after_build: std::sync::Mutex<Option<WarmHook>>,
    #[cfg(test)]
    after_idle: std::sync::Mutex<Option<WarmHook>>,
}

impl std::fmt::Debug for SearchWarmer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchWarmer")
            .field("dirty_gen", &self.dirty_gen.load(Ordering::Relaxed))
            .field("debounce_ms", &self.debounce_ms.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for SearchWarmer {
    fn default() -> Self {
        Self::with_debounce(DEBOUNCE)
    }
}

impl SearchWarmer {
    pub(crate) fn with_debounce(debounce: Duration) -> Self {
        Self {
            dirty_gen: AtomicU64::new(0),
            notify: Notify::new(),
            debounce_ms: AtomicU64::new(u64::try_from(debounce.as_millis()).unwrap_or(u64::MAX)),
            #[cfg(test)]
            test_now: std::sync::Mutex::new(None),
            #[cfg(test)]
            before_build: std::sync::Mutex::new(None),
            #[cfg(test)]
            after_build: std::sync::Mutex::new(None),
            #[cfg(test)]
            after_idle: std::sync::Mutex::new(None),
        }
    }

    fn debounce(&self) -> Duration {
        Duration::from_millis(self.debounce_ms.load(Ordering::Acquire))
    }

    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        self.test_now
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .unwrap_or_else(Instant::now)
    }

    #[cfg(test)]
    pub(crate) fn set_now(&self, now: Option<Instant>) {
        if let Ok(mut guard) = self.test_now.lock() {
            *guard = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_debounce(&self, debounce: Duration) {
        self.debounce_ms.store(
            u64::try_from(debounce.as_millis()).unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    /// Records a search-invalidating commit and wakes the keep-warm loop.
    pub(crate) fn invalidated(&self) {
        self.dirty_gen.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_one();
    }

    /// Wakes the keep-warm loop without marking a new invalidation (for
    /// example when an active scan finishes so a yielded rebuild can resume).
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
    }

    /// Test hook invoked on the blocking worker thread right before calling
    /// `warm_search_index_key`.
    #[cfg(test)]
    pub(crate) fn set_before_build(&self, hook: Option<WarmHook>) {
        if let Ok(mut guard) = self.before_build.lock() {
            *guard = hook;
        }
    }

    /// Test hook invoked on the blocking worker thread right after a warm pass
    /// completes (whether built, skipped, or cancelled).
    #[cfg(test)]
    pub(crate) fn set_after_build(&self, hook: Option<WarmHook>) {
        if let Ok(mut guard) = self.after_build.lock() {
            *guard = hook;
        }
    }

    /// Test hook invoked when the keep-warm loop observes `Ready::Idle` after
    /// checking and pruning active listeners.
    #[cfg(test)]
    pub(crate) fn set_after_idle(&self, hook: Option<WarmHook>) {
        if let Ok(mut guard) = self.after_idle.lock() {
            *guard = hook;
        }
    }

    #[cfg(test)]
    fn run_before_build(&self) {
        let hook = self.before_build.lock().ok().and_then(|g| g.clone());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    fn run_after_build(&self) {
        let hook = self.after_build.lock().ok().and_then(|g| g.clone());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    fn run_after_idle(&self) {
        let hook = self.after_idle.lock().ok().and_then(|g| g.clone());
        if let Some(hook) = hook {
            hook();
        }
    }
}

enum Ready {
    Idle,
    Yield,
    Build(Vec<i64>),
}

fn check_ready(core: &Core) -> Ready {
    let now = core.search_warmer().now();
    let Some(ready) = core.with_stores(|stores| {
        let Some(library) = core.library_in(stores) else {
            return Ready::Idle;
        };
        let used = library.search_cache().active_listeners_at(now, IDLE_LAPSE);
        if used.is_empty() {
            return Ready::Idle;
        }
        if stores.server().running("scan").unwrap_or(false) || library.is_rebuilding_history() {
            return Ready::Yield;
        }
        Ready::Build(used)
    }) else {
        return Ready::Idle;
    };
    ready
}

/// Runs the debounced keep-warm loop until `core` begins shutting down.
pub(crate) async fn run(core: Arc<Core>) {
    let warmer = core.search_warmer();
    let mut stop = core.shutdown_signal();
    let mut seen_gen = 0u64;

    loop {
        if *stop.borrow() {
            return;
        }
        let current = warmer.dirty_gen.load(Ordering::Acquire);
        if current == seen_gen {
            let notified = warmer.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if warmer.dirty_gen.load(Ordering::Acquire) != seen_gen {
                continue;
            }
            tokio::select! {
                biased;
                () = crate::dispatch::stopped(&mut stop) => return,
                () = &mut notified => continue,
            }
        }

        // Debounce: wait for a quiet window after the latest invalidating write.
        let mut target_gen = current;
        let debounce = warmer.debounce();
        if !debounce.is_zero() {
            loop {
                let notified = warmer.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let after = warmer.dirty_gen.load(Ordering::Acquire);
                if after != target_gen {
                    target_gen = after;
                    continue;
                }
                tokio::select! {
                    biased;
                    () = crate::dispatch::stopped(&mut stop) => return,
                    () = &mut notified => {
                        let next = warmer.dirty_gen.load(Ordering::Acquire);
                        if next != target_gen {
                            target_gen = next;
                        }
                    }
                    () = tokio::time::sleep(debounce) => break,
                }
            }
        }

        // Re-check shutdown and whether any listener has used search or a scan
        // is running before starting a read-only build.
        if *stop.borrow() {
            return;
        }
        let wake_for_yield = warmer.notify.notified();
        tokio::pin!(wake_for_yield);
        wake_for_yield.as_mut().enable();
        let listeners = match check_ready(&core) {
            Ready::Idle => {
                seen_gen = target_gen;
                #[cfg(test)]
                warmer.run_after_idle();
                continue;
            }
            Ready::Yield => {
                tokio::select! {
                    biased;
                    () = crate::dispatch::stopped(&mut stop) => return,
                    () = &mut wake_for_yield => {}
                    () = tokio::time::sleep(YIELD_POLL) => {}
                }
                continue;
            }
            Ready::Build(listeners) => listeners,
        };

        seen_gen = target_gen;
        let cancel = Arc::new(SearchWarmCancel::new());
        let cancel_bg = Arc::clone(&cancel);
        let core_bg = Arc::clone(&core);
        let warmer_bg = Arc::clone(&warmer);
        let guard = core.enter_in_flight();
        let mut build_handle = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let core = core_bg;
            #[cfg(test)]
            warmer_bg.run_before_build();
            let _ = &warmer_bg;
            core.with_stores(|stores| {
                let Some(library) = core.library_in(stores) else {
                    return;
                };
                for listener_key in listeners {
                    if cancel_bg.is_cancelled() {
                        return;
                    }
                    match library
                        .history()
                        .warm_search_index_key(listener_key, &cancel_bg)
                    {
                        Ok(true) => {
                            debug!(listener_key, "warmed History search index");
                        }
                        Ok(false)
                        | Err(ritornel_engine::Error::JobStopped(_))
                        | Err(ritornel_engine::Error::HistoryRebuilding) => {}
                        Err(error) => {
                            debug!(
                                listener_key,
                                %error,
                                "background History search index warm-up skipped"
                            );
                        }
                    }
                }
            });
            #[cfg(test)]
            warmer_bg.run_after_build();
        });

        tokio::select! {
            biased;
            () = crate::dispatch::stopped(&mut stop) => {
                cancel.cancel();
                let _ = build_handle.await;
                return;
            }
            _ = &mut build_handle => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use ritornel_contract::{HistorySearchParams, Id};
    use ritornel_engine::{
        Command, Fingerprint, InvalidationSet, LibraryStore, NewJob, OsEntropy, SearchWarmCancel,
        SystemClock, Today, WriteRequest, WriteScope, ZonePeriodRow,
    };

    use crate::dispatch::Core;
    use crate::testing;

    const T0: i64 = 1_763_000_000_000;
    const TODAY: Today = Today {
        now_ms: T0 + 86_400_000,
        year: 2025,
        month: 11,
        date: 20251114,
    };

    fn hub_core() -> (Arc<Core>, testing::Scratch, Arc<LibraryStore>, Id) {
        let (core, scratch) = testing::core();
        let dir = scratch.path().join("lib");
        std::fs::create_dir_all(&dir).unwrap();
        let lib_path = dir.join("library.db");
        let (store, _) = LibraryStore::create(
            &lib_path,
            &core
                .with_stores(|stores| stores.server().identity().unwrap().unwrap())
                .unwrap(),
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let listener = store.history().default_listener().unwrap().unwrap();
        store
            .history()
            .set_zone_periods(
                WriteRequest {
                    method: "history.setTimeZones",
                    command: None,
                    client: None,
                },
                listener,
                None,
                vec![ZonePeriodRow {
                    zone_name: "UTC".to_owned(),
                    from_ms: None,
                    to_ms: None,
                }],
                |n| n.to_string(),
            )
            .unwrap();
        let library = Arc::new(store);
        core.install_hub_for_test(Arc::clone(&library));
        (core, scratch, library, listener)
    }

    fn seed_scrobble(library: &LibraryStore, account: Id, at_ms: i64, artist: &str, title: &str) {
        let key = format!("{artist}:{title}:{at_ms}").into_bytes();
        let batch = ritornel_source::Batch {
            records: vec![ritornel_source::ImportRecord {
                source_key: key,
                played_at_ms: at_ms,
                track: ritornel_source::TrackText {
                    artist: artist.to_owned(),
                    album: Some("Daybreak".to_owned()),
                    title: title.to_owned(),
                },
                ids: ritornel_source::Identifiers::default(),
                payload_json: "{}".to_owned(),
            }],
            span: ritornel_source::Span {
                from_ms: at_ms - 1000,
                to_ms: at_ms + 1000,
            },
            cursor: format!("{at_ms}"),
        };
        library
            .history()
            .ingest(ritornel_engine::Observations::Imports {
                account,
                batch: &batch,
                full: false,
            })
            .unwrap();
    }

    fn search(
        library: &LibraryStore,
        listener: Id,
        query: &str,
    ) -> ritornel_contract::HistorySearchResults {
        library
            .history()
            .history_search(
                listener,
                HistorySearchParams {
                    query: query.to_owned(),
                    scope: None,
                    limit: Some(5),
                },
                TODAY,
            )
            .unwrap()
    }

    #[tokio::test]
    async fn no_build_happens_on_server_that_never_searched() {
        let (core, _scratch, library, _listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(10));
        let builds = Arc::new(AtomicUsize::new(0));
        let builds_hook = Arc::clone(&builds);
        warmer.set_before_build(Some(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-never", None)
            .unwrap();
        for i in 0..10 {
            seed_scrobble(&library, account, T0 + i * 60_000, "Quiet Band", "Signal");
        }
        // sleep: proving no background warm build starts when no search ever ran.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert!(
            !library.search_cache().has_used_listeners(),
            "never-searched hub must keep used_listeners empty"
        );

        core.begin_shutdown();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn burst_of_1000_invalidating_writes_causes_one_build() {
        let (core, _scratch, library, listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(80));
        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-burst", None)
            .unwrap();
        seed_scrobble(&library, account, T0, "Burst Band", "Opening");
        // First search marks listener used and builds once.
        let initial = search(&library, listener, "burst");
        assert_eq!(initial.artists.len(), 1);

        let builds = Arc::new(AtomicUsize::new(0));
        let builds_hook = Arc::clone(&builds);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));
        warmer.set_before_build(Some(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
        })));
        warmer.set_after_build(Some(Arc::new(move || {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        // Issue a tight burst of 1,000 invalidating writes (default SearchImpact::Invalidates).
        for i in 0..1_000u32 {
            library
                .write(
                    WriteRequest {
                        method: "test.burst",
                        command: None,
                        client: None,
                    }
                    .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                    move |_| Ok(i.to_string()),
                )
                .unwrap();
        }
        // Wait for the single coalesced background warm build to finish.
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("warm build did not complete in time")
            .unwrap();
        // sleep: confirming no second coalesced warm build fires after the first settles.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "1,000-write burst must coalesce into one background warm build"
        );
        // Next interactive search hits the warm cache without rebuilding.
        let hit = search(&library, listener, "burst");
        assert_eq!(hit.artists.len(), 1);

        core.begin_shutdown();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn search_during_inflight_build_waits_and_gets_new_index() {
        let (core, _scratch, library, listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(10));
        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-flight", None)
            .unwrap();
        seed_scrobble(&library, account, T0, "Flight Band", "Track One");
        assert_eq!(
            search(&library, listener, "flight").artists[0].heard.plays,
            1
        );

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        warmer.set_before_build(Some(Arc::new(move || {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        // Play #2 triggers a background warm build and pauses at `before_build`.
        seed_scrobble(&library, account, T0 + 120_000, "Flight Band", "Track One");
        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .await
        .unwrap();

        // While the warm build is in flight, play #3 lands too; an interactive
        // search arriving after play #3 must never read an older index.
        seed_scrobble(&library, account, T0 + 240_000, "Flight Band", "Track One");
        let _ = release_tx.send(());

        let res = search(&library, listener, "flight");
        assert_eq!(
            res.artists[0].heard.plays, 3,
            "interactive search must observe play #3 and never an older build"
        );

        core.begin_shutdown();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_mid_build_is_clean() {
        let (core, _scratch, library, listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(10));
        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-stop", None)
            .unwrap();
        seed_scrobble(&library, account, T0, "Shutdown Band", "Signal");
        assert_eq!(search(&library, listener, "shutdown").artists.len(), 1);

        // Also verify SearchWarmCancel directly returns JobStopped when cancelled.
        let cancel = SearchWarmCancel::new();
        cancel.cancel();
        assert!(matches!(
            library.history().warm_search_index_key(1, &cancel),
            Err(ritornel_engine::Error::JobStopped(_))
        ));

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
        warmer.set_before_build(Some(Arc::new(move || {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        seed_scrobble(&library, account, T0 + 120_000, "Shutdown Band", "Signal");
        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .await
        .unwrap();

        // Trigger server shutdown mid-build and release the barrier; the warm
        // task must cancel the build and exit promptly without hanging.
        core.begin_shutdown();
        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("search_warm task hung on shutdown mid-build")
            .unwrap();
    }

    #[tokio::test]
    async fn keep_warm_yields_to_running_scan() {
        let (core, _scratch, library, listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(10));
        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-scan", None)
            .unwrap();
        seed_scrobble(&library, account, T0, "Yield Band", "Track");
        assert_eq!(search(&library, listener, "yield").artists.len(), 1);

        // Claim a running `"scan"` job in server.db so `running("scan") == true`.
        let boot = Id::from_bytes([0x5a; 16]);
        let scan_row = core
            .with_stores(|stores| {
                let cmd = Command {
                    id: Id::from_bytes([0x5b; 16]),
                    fingerprint: Fingerprint::of("library.scan", b"yield"),
                };
                let new = NewJob {
                    kind: "scan",
                    dedupe_key: "music".to_owned(),
                    target: Id::from_bytes([0x5c; 16]),
                    target_kind: "source",
                    params_json: "{}".to_owned(),
                    session: None,
                };
                stores.server().start_job(cmd, "library.scan", new).unwrap();
                stores.server().claim_job(boot).unwrap().unwrap().id
            })
            .unwrap();

        let builds = Arc::new(AtomicUsize::new(0));
        let builds_hook = Arc::clone(&builds);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));
        warmer.set_before_build(Some(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
        })));
        warmer.set_after_build(Some(Arc::new(move || {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        seed_scrobble(&library, account, T0 + 120_000, "Yield Band", "Track");
        // sleep: proving keep-warm yields while a scan job is running.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "keep-warm must yield while a scan is running"
        );

        // Finish the scan and wake keep-warm; the rebuild must now run once.
        core.with_stores(|stores| {
            stores
                .server()
                .finish_job(scan_row, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        });
        core.wake_search_warm();
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("keep-warm did not resume after scan finished")
            .unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        core.begin_shutdown();
        task.await.unwrap();
    }

    #[test]
    fn active_listeners_at_prunes_at_exact_idle_lapse_boundary() {
        let slot = ritornel_engine::SearchCacheSlot::default();
        let t0 = std::time::Instant::now();
        slot.mark_used_at(7, t0);
        let before = t0 + super::IDLE_LAPSE - Duration::from_secs(1);
        assert_eq!(slot.active_listeners_at(before, super::IDLE_LAPSE), vec![7]);
        assert!(slot.has_used_listeners());
        assert!(
            slot.active_listeners_at(t0 + super::IDLE_LAPSE, super::IDLE_LAPSE)
                .is_empty()
        );
        assert!(!slot.has_used_listeners());
    }

    #[tokio::test]
    async fn keep_warm_lapses_after_idle_window_and_restarts_on_next_search() {
        let (core, _scratch, library, listener) = hub_core();
        let warmer = core.search_warmer();
        warmer.set_debounce(Duration::from_millis(10));
        let account = library
            .history()
            .ensure_service_account("lastfm", "warm-lapse", None)
            .unwrap();
        seed_scrobble(&library, account, T0, "Lapse Band", "Track One");
        assert_eq!(search(&library, listener, "lapse").artists.len(), 1);
        let active = library.search_cache().active_listeners(super::IDLE_LAPSE);
        assert_eq!(active.len(), 1);
        let listener_key = active[0];
        let t0 = library
            .search_cache()
            .last_used_at(listener_key)
            .expect("search must record last-used instant");

        let builds = Arc::new(AtomicUsize::new(0));
        let builds_hook = Arc::clone(&builds);
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        warmer.set_before_build(Some(Arc::new(move || {
            builds_hook.fetch_add(1, Ordering::SeqCst);
        })));
        warmer.set_after_build(Some(Arc::new(move || {
            let _ = done_tx.send(());
        })));
        warmer.set_after_idle(Some(Arc::new(move || {
            let _ = idle_tx.send(());
        })));
        let task = tokio::spawn(super::run(Arc::clone(&core)));

        // Edge 1: explicit instant strictly inside the 30-minute idle lapse
        // window (t0 + 29m59s) still keeps the index warm, independent of real
        // wall-clock time spent before the worker wakes.
        warmer.set_now(Some(t0 + super::IDLE_LAPSE - Duration::from_secs(1)));
        seed_scrobble(&library, account, T0 + 120_000, "Lapse Band", "Track Two");
        tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
            .await
            .expect("build within idle lapse window did not run")
            .unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(library.search_cache().has_used_listeners());

        // Edge 2: explicit instant at the 30-minute idle lapse boundary
        // (t0 + 30m00s) causes keep-warm to observe Ready::Idle and prune the
        // idle listener without rebuilding; wait on the idle/prune event itself.
        warmer.set_now(Some(t0 + super::IDLE_LAPSE));
        seed_scrobble(&library, account, T0 + 240_000, "Lapse Band", "Track Three");
        tokio::time::timeout(Duration::from_secs(5), idle_rx.recv())
            .await
            .expect("keep-warm did not process idle lapse pruning")
            .unwrap();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "keep-warm must stop rebuilding once IDLE_LAPSE has elapsed"
        );
        assert!(
            !library.search_cache().has_used_listeners(),
            "lapsed listener must be pruned from active keep-warm listeners"
        );

        // Next interactive search restarts keep-warm so subsequent invalidating
        // writes rebuild off-path again.
        assert_eq!(search(&library, listener, "lapse").songs.len(), 3);
        let t1 = library
            .search_cache()
            .last_used_at(listener_key)
            .expect("fresh search must record a new last-used instant");
        warmer.set_now(Some(t1));
        seed_scrobble(&library, account, T0 + 360_000, "Lapse Band", "Track Four");
        tokio::time::timeout(Duration::from_secs(5), done_rx.recv())
            .await
            .expect("keep-warm did not restart after a fresh search")
            .unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);

        core.begin_shutdown();
        task.await.unwrap();
    }
}
