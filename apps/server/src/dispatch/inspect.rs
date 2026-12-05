//! Read-only database inspection, provenance, conflicts, and revision log
//! handlers (`inspect.*` and `library.revisions`). See "Database inspection" in
//! docs/internals/contract.md.

use std::collections::HashMap;
use std::path::Path;

use ritornel_contract::{
    ActiveOutputRuntime, CONTRACT_VERSION, ConflictsReport, DEFAULT_LOG_LIMIT, DbInspection,
    EntityProvenance, ErrorCode, InspectConflictsParams, InspectDb, InspectEntityParams,
    InspectPlayParams, InspectTableParams, LibraryRevisionsPage, LibraryRevisionsParams,
    LinkRuntime, MAX_LOG_LIMIT, OutboxDepths, OutputProblem, PlayProvenance, QueueDepths, RpcError,
    RuntimeSnapshot, ServerLogs, ServerLogsParams, StorageStatus, TablePage,
};
use ritornel_engine::{InspectTableError, LibraryQueueDepths};

use super::{Core, Stores, lock};

/// Maximum recursion depth and directory entries when summing data-dir
/// subdirectories (`cache/`, `backups/`, `logs/`) for `inspect.runtime`.
const STORAGE_WALK_MAX_DEPTH: usize = 4;
const STORAGE_WALK_MAX_ENTRIES: usize = 50_000;

fn db_file_sizes(path: &Path) -> Option<(u64, u64)> {
    let main = std::fs::metadata(path).ok()?.len();
    let mut wal_os = path.as_os_str().to_owned();
    wal_os.push("-wal");
    let wal = std::fs::metadata(Path::new(&wal_os))
        .map(|meta| meta.len())
        .unwrap_or(0);
    Some((main, wal))
}

fn db_total_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let mut os = path.as_os_str().to_owned();
        os.push(suffix);
        if let Ok(meta) = std::fs::symlink_metadata(Path::new(&os))
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Sums regular file sizes under a small data-directory subtree without
/// following symlinks. Missing directories return `(0, false)`. Returns
/// `(_, true)` if traversal stopped early due to the depth or entry cap or an
/// unreadable directory.
fn dir_bytes(root: &Path) -> (u64, bool) {
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (0, false),
        Err(_) => return (0, true),
    };
    if !meta.is_dir() {
        return (0, false);
    }
    let mut total = 0u64;
    let mut seen = 0usize;
    let mut truncated = false;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            truncated = true;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                truncated = true;
                continue;
            };
            if seen >= STORAGE_WALK_MAX_ENTRIES {
                return (total, true);
            }
            seen += 1;
            let Ok(kind) = entry.file_type() else {
                truncated = true;
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                } else {
                    truncated = true;
                }
            } else if kind.is_dir() {
                if depth < STORAGE_WALK_MAX_DEPTH {
                    stack.push((entry.path(), depth + 1));
                } else {
                    truncated = true;
                }
            }
        }
    }
    (total, truncated)
}

fn map_inspect_error(error: InspectTableError) -> RpcError {
    match error {
        InspectTableError::Forbidden(message) => RpcError::new(ErrorCode::Forbidden, message),
        InspectTableError::NotFound(message) => RpcError::new(ErrorCode::NotFound, message),
        InspectTableError::Invalid(message) => RpcError::new(ErrorCode::Invalid, message),
        InspectTableError::Engine(error) => RpcError::new(ErrorCode::Internal, error.to_string()),
    }
}

fn no_library() -> RpcError {
    RpcError::new(ErrorCode::Invalid, "this server holds no library")
        .with_detail("reason", "no_library")
}

impl Core {
    /// `inspect.db`: schema, sizes, migrations, and queue depths.
    pub(super) fn inspect_db(&self, stores: &Stores) -> Result<DbInspection, RpcError> {
        let server_sizes = db_file_sizes(&self.dir.server_db());
        let server = stores
            .server
            .ops_db(server_sizes)
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
        let srv_queues = stores
            .server
            .queue_depths()
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;

        let library_guard = stores.library_read();
        let (library, library_revision, lib_queues) = match library_guard.as_ref() {
            Some(lib) => {
                let lib_sizes = db_file_sizes(&self.dir.library_db());
                let summary = lib
                    .ops_db(lib_sizes)
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
                let queues = lib
                    .queue_depths()
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
                let rev = lib
                    .meta()
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?
                    .revision;
                let rev_u64 = u64::try_from(rev).unwrap_or(0);
                (Some(summary), Some(rev_u64), queues)
            }
            None => (None, None, LibraryQueueDepths::default()),
        };

        Ok(DbInspection {
            server,
            library,
            library_revision,
            queues: QueueDepths {
                outbox: srv_queues.outbox,
                listen_staging_open: srv_queues.listen_staging_open,
                listen_staging_closed: srv_queues.listen_staging_closed,
                history_delivery_pending: lib_queues.history_delivery_pending,
                history_delivery_refused: lib_queues.history_delivery_refused,
                history_delivery_unknown: lib_queues.history_delivery_unknown,
                history_ingest_conflicts: lib_queues.history_ingest_conflicts,
            },
        })
    }

    /// `inspect.table`: paged read-only view of a browsable table.
    pub(super) fn inspect_table(
        &self,
        stores: &Stores,
        params: &InspectTableParams,
        show_paths: bool,
    ) -> Result<TablePage, RpcError> {
        match params.db {
            InspectDb::Server => stores
                .server
                .ops_table(params, show_paths)
                .map_err(map_inspect_error),
            InspectDb::Library => {
                let library = stores.library_read();
                let Some(lib) = library.as_ref() else {
                    if self.uplink().is_some() {
                        return Err(RpcError::new(
                            ErrorCode::Unsupported,
                            "the library database lives on the hub",
                        )
                        .with_detail("reason", "on_the_hub"));
                    }
                    return Err(no_library());
                };
                lib.ops_table(params).map_err(map_inspect_error)
            }
        }
    }

    /// `inspect.entity`: full provenance chain for an entity.
    pub(super) fn inspect_entity(
        &self,
        stores: &Stores,
        params: &InspectEntityParams,
        show_paths: bool,
    ) -> Result<EntityProvenance, RpcError> {
        let local_roots: Option<HashMap<String, String>> = if show_paths {
            let roots = stores
                .server
                .roots()
                .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
            Some(roots.into_iter().collect())
        } else {
            None
        };
        let library = stores.library_read();
        let Some(lib) = library.as_ref() else {
            return Err(no_library());
        };
        lib.inspect_entity(params.kind, params.id, self.server_id, local_roots)
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "entity not found"))
    }

    /// `inspect.play`: derived play with observations, deliveries, and corrections.
    pub(super) fn inspect_play(
        &self,
        stores: &Stores,
        params: &InspectPlayParams,
    ) -> Result<PlayProvenance, RpcError> {
        let library = stores.library_read();
        let Some(lib) = library.as_ref() else {
            return Err(no_library());
        };
        lib.inspect_play(params.play_id)
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "play event not found"))
    }

    /// `inspect.conflicts`: paged ingest conflicts, stuck deliveries, and waiting outbox items.
    pub(super) fn inspect_conflicts(
        &self,
        stores: &Stores,
        params: &InspectConflictsParams,
        show_paths: bool,
    ) -> Result<ConflictsReport, RpcError> {
        let outbox = stores
            .server
            .inspect_outbox(params.offset, params.limit, show_paths)
            .map_err(map_inspect_error)?;
        let library = stores.library_read();
        let (ingest_conflicts_total, ingest_conflicts, stuck_deliveries_total, stuck_deliveries) =
            match library.as_ref() {
                Some(lib) => {
                    let lib_conflicts = lib
                        .inspect_conflicts(params.offset, params.limit)
                        .map_err(map_inspect_error)?;
                    (
                        lib_conflicts.ingest_conflicts_total,
                        lib_conflicts.ingest_conflicts,
                        lib_conflicts.stuck_deliveries_total,
                        lib_conflicts.stuck_deliveries,
                    )
                }
                None => (0, Vec::new(), 0, Vec::new()),
            };
        Ok(ConflictsReport {
            ingest_conflicts_total,
            ingest_conflicts,
            stuck_deliveries_total,
            stuck_deliveries,
            outbox_total: outbox.total,
            outbox: outbox.items,
        })
    }

    /// `library.revisions`: paged `library_revision` write log.
    pub(super) fn library_revisions(
        &self,
        stores: &Stores,
        params: &LibraryRevisionsParams,
    ) -> Result<LibraryRevisionsPage, RpcError> {
        let library = stores.library_read();
        let Some(lib) = library.as_ref() else {
            return Err(no_library());
        };
        lib.library_revisions(params.offset, params.limit)
            .map_err(map_inspect_error)
    }

    /// `inspect.runtime`: on-demand process, outbox, storage, audio pipeline,
    /// and satellite link/master-pull diagnostics. Takes the `stores` lock only
    /// briefly for `outbox_depths` so filesystem walks never hold it.
    pub(super) fn inspect_runtime(&self) -> Result<RuntimeSnapshot, RpcError> {
        let now_ms = self.clock.now_ms();
        let uptime_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let depths = self
            .with_stores(|stores| {
                stores
                    .server
                    .outbox_depths(now_ms)
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))
            })
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))??;

        let audio = if self.has_player() {
            // Pure in-memory read; hold the player lock across both
            // `output_runtime()` and `AudioTelemetry::snapshot()` (matching the
            // actor's lock order) so a concurrent diagnostics flush cannot
            // double-count a pending glitch delta. When a slow open is in
            // flight, serve the cached snapshot with zero pending glitches.
            let guard = self.own.lock_unless_opening();
            let (runtime, failing, pending) = if let Some(guard) = guard.as_ref() {
                guard
                    .as_ref()
                    .map(ritornel_engine::playback::Player::output_runtime)
                    .unwrap_or_default()
            } else {
                super::lock(&self.own.live)
                    .as_ref()
                    .map(|v| {
                        (
                            v.output_runtime.clone(),
                            v.output_failing.clone(),
                            ritornel_engine::playback::PendingAudioGlitches::default(),
                        )
                    })
                    .unwrap_or_default()
            };
            let output = runtime.map(|rt| ActiveOutputRuntime {
                name: rt.name,
                sample_rate_hz: rt.sample_rate_hz,
                channels: rt.channels,
                resampling: rt.resampling,
                ring_capacity_frames: rt.ring_capacity_frames,
                ring_fill_frames: rt.ring_fill_frames,
            });
            let problem = failing.map(|f| OutputProblem {
                since: f.since_ms,
                detail: f.detail,
                reason: f.reason,
                source: f.source,
            });
            Some(
                self.services
                    .audio_telemetry
                    .snapshot(now_ms, output, problem, pending),
            )
        } else {
            None
        };

        let storage = self.storage_status();

        let link = self.uplink().map(|uplink| {
            let metrics = self.hub_cache.pull_metrics();
            let (reconnects, last_rtt_ms) = uplink.metrics();
            let (cached_entries, cached_bytes) =
                crate::hub_catalog::cache_usage(&self.dir.root().join("cache").join("audio"));
            LinkRuntime {
                last_pull: metrics.last_pull,
                worst_pull: metrics.worst_pull,
                cache_hits: metrics.cache_hits,
                cache_misses: metrics.cache_misses,
                cached_entries,
                cached_bytes,
                reconnects,
                last_rtt_ms,
            }
        });

        let (name, role) = {
            let this = lock(&self.this);
            (this.name.clone(), this.role)
        };
        Ok(RuntimeSnapshot {
            server_id: self.server_id,
            name,
            role,
            started_at_ms: self.started_at_ms,
            uptime_ms,
            version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
            contract_version: CONTRACT_VERSION,
            outbox: OutboxDepths {
                pending: depths.pending,
                ready: depths.ready,
                quarantined: depths.quarantined,
            },
            storage,
            audio,
            link,
        })
    }

    /// `server.logs`: bounded tail of structured JSONL server logs.
    pub(super) fn server_logs(&self, params: &ServerLogsParams) -> Result<ServerLogs, RpcError> {
        let limit = match params.limit {
            None => DEFAULT_LOG_LIMIT,
            Some(0) => {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    format!("limit must be between 1 and {MAX_LOG_LIMIT}"),
                )
                .with_detail("field", "limit"));
            }
            Some(n) if n > MAX_LOG_LIMIT => {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    format!("limit must be at most {MAX_LOG_LIMIT}"),
                )
                .with_detail("field", "limit"));
            }
            Some(n) => n,
        };
        let (entries, truncated) = crate::logs::tail(
            &self.dir.logs(),
            usize::try_from(limit).unwrap_or(DEFAULT_LOG_LIMIT as usize),
            params.min_level,
            params.since_ms,
        );
        Ok(ServerLogs {
            server_id: self.server_id,
            name: self.name(),
            entries,
            truncated,
        })
    }

    /// Bounded data-directory storage summary for `inspect.runtime`.
    /// `local_backups_bytes` counts `<data-dir>/backups` only; an externally
    /// configured backup directory is not walked.
    fn storage_status(&self) -> StorageStatus {
        let (available_bytes, total_bytes) = match crate::platform::disk_space(self.dir.root()) {
            Some((available, total)) => (Some(available), Some(total)),
            None => (None, None),
        };
        let library_db_path = self.dir.library_db();
        let library_db_bytes = library_db_path
            .exists()
            .then(|| db_total_bytes(&library_db_path));
        let (cache_bytes, cache_truncated) = dir_bytes(&self.dir.root().join("cache"));
        let (local_backups_bytes, backups_truncated) = dir_bytes(&self.dir.backups());
        let (logs_bytes, logs_truncated) = dir_bytes(&self.dir.logs());
        StorageStatus {
            available_bytes,
            total_bytes,
            library_db_bytes,
            server_db_bytes: db_total_bytes(&self.dir.server_db()),
            cache_bytes,
            local_backups_bytes,
            logs_bytes,
            truncated: cache_truncated || backups_truncated || logs_truncated,
        }
    }
}
