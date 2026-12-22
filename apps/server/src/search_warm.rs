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
use std::time::Duration;

use ritornel_engine::SearchWarmCancel;
use tokio::sync::Notify;
use tracing::debug;

use crate::dispatch::Core;

/// Quiet window after a search-invalidating commit before starting an off-path
/// search index rebuild.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Duration with no `history.search` call after which background keep-warm
/// lapses until the next search restarts it.
const IDLE_LAPSE: Duration = Duration::from_secs(30 * 60);

/// Fallback poll interval while yielding to an active scan or history rebuild.
const YIELD_POLL: Duration = Duration::from_millis(250);

/// Shared trigger notifying the background keep-warm task after commits that
/// invalidate the History search index (and after scans finish).
#[derive(Debug, Default)]
pub(crate) struct SearchWarmer {
    dirty_gen: AtomicU64,
    notify: Notify,
}

impl SearchWarmer {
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
}

enum Ready {
    Idle,
    Yield,
    Build(Vec<i64>),
}

fn check_ready(core: &Core) -> Ready {
    let now = tokio::time::Instant::now().into_std();
    let Some(ready) = core.with_stores(|stores| {
        let Some(library) = core.library_in(stores) else {
            return Ready::Idle;
        };
        let used = library.search_cache().active_listeners(now, IDLE_LAPSE);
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
                () = &mut notified => {}
                () = tokio::time::sleep(DEBOUNCE) => break,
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
        let guard = core.enter_in_flight();
        let mut build_handle = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let core = core_bg;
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
    //! The loop runs on a paused clock, which moves only when every task waits
    //! for it and no build is on the blocking pool. So a minute of it is one in
    //! which the loop has done all it was going to do, however long that took.

    use std::sync::Arc;
    use std::time::Duration;

    use ritornel_contract::{HistorySearchParams, HistorySearchResults, Id};
    use ritornel_engine::{
        Command, Fingerprint, InvalidationSet, LibraryStore, NewJob, SearchCacheSlot, Today,
        WriteRequest, WriteScope,
    };
    use tokio::task::JoinHandle;

    use super::{DEBOUNCE, IDLE_LAPSE};
    use crate::dispatch::Core;
    use crate::testing;

    const T0: i64 = 1_763_000_000_000;
    const TODAY: Today = Today {
        now_ms: T0 + 86_400_000,
        year: 2025,
        month: 11,
        date: 20251114,
    };

    fn request(method: &'static str) -> WriteRequest {
        WriteRequest {
            method,
            command: None,
            client: None,
        }
    }

    /// A hub whose keep-warm loop runs.
    struct Rig {
        core: Arc<Core>,
        library: Arc<LibraryStore>,
        account: Id,
        listener: Id,
        warming: JoinHandle<()>,
        _scratch: testing::Scratch,
    }

    impl Rig {
        fn new() -> Self {
            let (core, scratch) = testing::core();
            let library = testing::create_library(&core);
            let account = library
                .history()
                .ensure_service_account("lastfm", "someone", None)
                .unwrap();
            let listener = library.first_listener().unwrap().unwrap();
            let warming = tokio::spawn(super::run(Arc::clone(&core)));
            Self {
                core,
                library,
                account,
                listener,
                warming,
                _scratch: scratch,
            }
        }

        fn cache(&self) -> Arc<SearchCacheSlot> {
            self.library.search_cache()
        }

        /// Plays `title` once, `minutes` after `T0`.
        fn play(&self, minutes: i64, title: &str) {
            let at_ms = T0 + minutes * 60_000;
            let batch = ritornel_source::Batch {
                records: vec![ritornel_source::ImportRecord {
                    source_key: at_ms.to_be_bytes().to_vec(),
                    played_at_ms: at_ms,
                    track: ritornel_source::TrackText {
                        artist: "Rhea Prieto".to_owned(),
                        album: Some("Low Fog".to_owned()),
                        title: title.to_owned(),
                    },
                    ids: ritornel_source::Identifiers::default(),
                    payload_json: "{}".to_owned(),
                }],
                span: ritornel_source::Span {
                    from_ms: at_ms,
                    to_ms: at_ms + 1,
                },
                cursor: "{}".to_owned(),
            };
            self.library
                .history()
                .ingest(ritornel_engine::Observations::Imports {
                    account: self.account,
                    batch: &batch,
                    full: false,
                })
                .unwrap();
        }

        fn search(&self, query: &str) -> HistorySearchResults {
            search(&self.library, self.listener, query)
        }

        /// The keep-warm loop ends on a stop.
        async fn stop(self) {
            self.core.begin_shutdown();
            self.warming.await.unwrap();
        }
    }

    fn search(library: &LibraryStore, listener: Id, query: &str) -> HistorySearchResults {
        let params = HistorySearchParams {
            query: query.to_owned(),
            scope: None,
            limit: None,
        };
        library
            .history()
            .history_search(listener, params, TODAY)
            .unwrap()
    }

    /// Lets the loop do all it is going to do.
    async fn settle() {
        // sleep: on the paused clock, which passes only once the loop waits.
        tokio::time::sleep(Duration::from_secs(60)).await;
    }

    fn now() -> std::time::Instant {
        tokio::time::Instant::now().into_std()
    }

    #[tokio::test(start_paused = true)]
    async fn no_build_without_search() {
        let rig = Rig::new();
        for minutes in 0..10 {
            rig.play(minutes, "Driftwood");
        }
        settle().await;
        assert_eq!(rig.cache().build_count(), 0);
        rig.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn burst_of_1000_invalidating_writes_causes_one_build() {
        let rig = Rig::new();
        rig.play(0, "Driftwood");
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        let searched = rig.cache().build_count();

        for _ in 0..1_000 {
            let scoped =
                request("test.burst").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            rig.library.write(scoped, |_| Ok(String::new())).unwrap();
            // sleep: on the paused clock, less than the quiet the loop waits for.
            tokio::time::sleep(DEBOUNCE / 2).await;
        }
        assert_eq!(rig.cache().build_count(), searched, "built during a burst");
        settle().await;
        assert_eq!(rig.cache().build_count(), searched + 1);

        // The next search finds the index warm.
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        assert_eq!(rig.cache().build_count(), searched + 1);
        rig.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn search_and_warm_up_share_one_build() {
        let rig = Rig::new();
        rig.play(0, "Driftwood");
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        let searched = rig.cache().build_count();

        let cache = rig.cache();
        let turn = cache.build_turn().unwrap();
        rig.play(1, "Lanternfish");
        let mut in_flight = rig.core.in_flight_rx();
        in_flight.wait_for(|&count| count > 0).await.unwrap();
        // The warm-up waits for its turn, and a play lands before it has it.
        rig.play(2, "Paper Kites");
        let (library, listener) = (Arc::clone(&rig.library), rig.listener);
        let found = tokio::task::spawn_blocking(move || search(&library, listener, "paper kites"));
        drop(turn);

        assert_eq!(found.await.unwrap().songs.len(), 1);
        settle().await;
        assert_eq!(rig.cache().build_count(), searched + 1);
        rig.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_cancels_build_in_flight() {
        let rig = Rig::new();
        rig.play(0, "Driftwood");
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        let cache = rig.cache();
        let searched = cache.build_count();

        let turn = cache.build_turn().unwrap();
        rig.play(1, "Lanternfish");
        let mut in_flight = rig.core.in_flight_rx();
        in_flight.wait_for(|&count| count > 0).await.unwrap();
        rig.core.begin_shutdown();
        // The loop, woken by the stop, runs before this task does again.
        tokio::task::yield_now().await;
        drop(turn);

        rig.stop().await;
        assert_eq!(cache.build_count(), searched);
    }

    #[tokio::test(start_paused = true)]
    async fn keep_warm_yields_to_running_scan() {
        let rig = Rig::new();
        rig.play(0, "Driftwood");
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        let searched = rig.cache().build_count();

        let scan = rig
            .core
            .with_stores(|stores| {
                let command = Command {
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
                let server = stores.server();
                server.start_job(command, "library.scan", new).unwrap();
                let boot = Id::from_bytes([0x5a; 16]);
                server.claim_job(boot).unwrap().unwrap().id
            })
            .unwrap();
        rig.play(1, "Lanternfish");
        settle().await;
        assert_eq!(rig.cache().build_count(), searched, "built during a scan");

        rig.core.with_stores(|stores| {
            stores
                .server()
                .finish_job(scan, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        });
        rig.core.wake_search_warm();
        settle().await;
        assert_eq!(rig.cache().build_count(), searched + 1);
        rig.stop().await;
    }

    #[test]
    fn listener_is_active_until_exact_idle_lapse() {
        let cache = SearchCacheSlot::default();
        let used = std::time::Instant::now();
        cache.mark_used(7, used);
        let just_before = used + IDLE_LAPSE - Duration::from_nanos(1);
        assert_eq!(cache.active_listeners(just_before, IDLE_LAPSE), [7]);
        assert!(
            cache
                .active_listeners(used + IDLE_LAPSE, IDLE_LAPSE)
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn keep_warm_lapses_when_idle_and_restarts_on_search() {
        let rig = Rig::new();
        let cache = rig.cache();
        rig.play(0, "Driftwood");
        assert_eq!(rig.search("driftwood").songs.len(), 1);
        let listener = cache.active_listeners(now(), IDLE_LAPSE)[0];
        let searched = cache.build_count();

        // The loop looks once the writes have been quiet, `DEBOUNCE` after one.
        cache.mark_used(listener, now());
        tokio::time::advance(IDLE_LAPSE - DEBOUNCE * 2).await;
        rig.play(1, "Lanternfish");
        settle().await;
        assert_eq!(cache.build_count(), searched + 1, "within the window");

        cache.mark_used(listener, now());
        tokio::time::advance(IDLE_LAPSE).await;
        rig.play(2, "Paper Kites");
        settle().await;
        assert_eq!(cache.build_count(), searched + 1, "after the window");

        // A search makes its listener active again. It says when by the real
        // clock, so the paused one is given here.
        assert_eq!(rig.search("paper kites").songs.len(), 1);
        let real = std::time::Instant::now();
        assert_eq!(cache.active_listeners(real, IDLE_LAPSE), [listener]);
        cache.mark_used(listener, now());
        rig.play(3, "Tin Weather");
        settle().await;
        assert_eq!(cache.build_count(), searched + 3, "searched, then warmed");
        rig.stop().await;
    }
}
