//! Provisional album credits job, on-disk cache, and RPC handlers.
//!
//! Reads use local state only (never waiting on the network). Lookups run as a
//! managed hub job over the shared `MusicBrainz` client at background priority,
//! gated behind the off-by-default `musicbrainz_credits` server setting.

use std::collections::BTreeMap;
#[cfg(feature = "musicbrainz")]
use std::io::Write;
#[cfg(feature = "musicbrainz")]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[cfg(feature = "musicbrainz")]
use ritornel_contract::Id;
use ritornel_contract::{
    ArtistId, CommandId, ErrorCode, ErrorReason, Permission, Receipt, ReleaseGroupId, ReleaseId,
    RpcError,
};
use ritornel_engine::{
    AlbumCredits, AlbumLookupTarget, Command, ContributorAlbumMatch, Fingerprint, ProjectedCredit,
    RoleFilter, albums_for_contributor, normalize_contributor_mbid,
};
#[cfg(feature = "musicbrainz")]
use ritornel_engine::{JobState, NewJob};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(feature = "musicbrainz")]
use tempfile::NamedTempFile;
use tokio::sync::RwLock;
use tracing::warn;

use crate::data_dir::DataDir;
use crate::dispatch::{Core, job_for};
use crate::session::Session;

/// Job kind stored in `server.db` for background credits refreshes.
pub(crate) const CREDITS_JOB: &str = "credits.refresh";

/// Provisional RPC method names (kept outside `ritornel-contract` until the
/// contract and migration shape are locked).
pub(crate) const METHOD_REFRESH: &str = "credits.refresh";
pub(crate) const METHOD_ALBUM: &str = "credits.album";
pub(crate) const METHOD_CONTRIBUTOR: &str = "credits.contributor";

const CACHE_FORMAT_VERSION: u32 = 1;
const CACHE_FILE_NAME: &str = "credits.json";

/// Verbatim MusicBrainz reply kept in the provisional cache so credits can be
/// traced end to end and re-projected offline.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedReply {
    pub(crate) provider: String,
    pub(crate) entity_kind: String,
    pub(crate) requested_mbid: String,
    pub(crate) request_url: String,
    pub(crate) status: u16,
    pub(crate) fetched_at_ms: i64,
    pub(crate) body: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreditsCache {
    version: u32,
    #[serde(default)]
    replies: BTreeMap<String, CachedReply>,
    #[serde(default)]
    albums: BTreeMap<String, AlbumCredits>,
}

/// Provisional on-disk cache (`<data-dir>/cache/credits.json`) mirrored in RAM
/// behind an async-safe lock (no lock poisoning).
#[derive(Debug)]
pub(crate) struct CreditsStore {
    #[cfg(feature = "musicbrainz")]
    cache_dir: PathBuf,
    #[cfg(feature = "musicbrainz")]
    tmp_dir: PathBuf,
    #[cfg(feature = "musicbrainz")]
    cache_path: PathBuf,
    state: RwLock<CreditsCache>,
}

impl CreditsStore {
    /// Loads `<data-dir>/cache/credits.json` if present; starts empty otherwise.
    pub(crate) fn open(dir: &DataDir) -> Self {
        let cache_dir = dir.root().join("cache");
        #[cfg(feature = "musicbrainz")]
        let tmp_dir = cache_dir.join("tmp");
        let cache_path = cache_dir.join(CACHE_FILE_NAME);
        let loaded = match std::fs::read_to_string(&cache_path) {
            Ok(text) => match serde_json::from_str::<CreditsCache>(&text) {
                Ok(cache) if cache.version == CACHE_FORMAT_VERSION => cache,
                Ok(_) => CreditsCache {
                    version: CACHE_FORMAT_VERSION,
                    ..Default::default()
                },
                Err(error) => {
                    warn!(%error, path = %cache_path.display(), "ignoring unreadable provisional credits cache");
                    CreditsCache {
                        version: CACHE_FORMAT_VERSION,
                        ..Default::default()
                    }
                }
            },
            Err(_) => CreditsCache {
                version: CACHE_FORMAT_VERSION,
                ..Default::default()
            },
        };
        Self {
            #[cfg(feature = "musicbrainz")]
            cache_dir,
            #[cfg(feature = "musicbrainz")]
            tmp_dir,
            #[cfg(feature = "musicbrainz")]
            cache_path,
            state: RwLock::new(loaded),
        }
    }

    #[cfg(feature = "musicbrainz")]
    fn cached_reply(&self, key: &str) -> Option<CachedReply> {
        self.state.blocking_read().replies.get(key).cloned()
    }

    #[cfg(feature = "musicbrainz")]
    fn publish_album(
        &self,
        replies: Vec<(String, CachedReply)>,
        album: AlbumCredits,
    ) -> Result<(), String> {
        let mut guard = self.state.blocking_write();
        guard.version = CACHE_FORMAT_VERSION;
        for (key, reply) in replies {
            guard.replies.insert(key, reply);
        }
        guard.albums.insert(album.release_id.to_string(), album);
        self.save_locked(&guard)
    }

    #[cfg(feature = "musicbrainz")]
    fn save_locked(&self, cache: &CreditsCache) -> Result<(), String> {
        std::fs::create_dir_all(&self.cache_dir)
            .map_err(|e| format!("cannot create credits cache directory: {e}"))?;
        std::fs::create_dir_all(&self.tmp_dir)
            .map_err(|e| format!("cannot create credits cache tmp directory: {e}"))?;
        let bytes = serde_json::to_vec(cache)
            .map_err(|e| format!("cannot serialize credits cache: {e}"))?;
        let mut temp = NamedTempFile::new_in(&self.tmp_dir)
            .map_err(|e| format!("cannot stage credits cache file: {e}"))?;
        temp.write_all(&bytes)
            .and_then(|()| temp.as_file().sync_all())
            .map_err(|e| format!("cannot write credits cache file: {e}"))?;
        temp.persist(&self.cache_path)
            .map_err(|e| format!("cannot commit credits cache file: {e}"))?;
        Ok(())
    }

    fn snapshot(&self) -> CreditsCache {
        self.state.blocking_read().clone()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RefreshParams {
    command_id: CommandId,
    #[serde(default)]
    album_id: Option<String>,
    #[serde(default)]
    force: bool,
}

#[cfg(feature = "musicbrainz")]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshJobParams {
    release_id: Option<ReleaseId>,
    force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AlbumCreditsParams {
    album_id: String,
    #[serde(default)]
    include_trace: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContributorCreditsParams {
    contributor_id: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalArtistLink {
    artist_id: ArtistId,
    name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumCreditRow {
    #[serde(flatten)]
    credit: ProjectedCredit,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_artist_id: Option<ArtistId>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplyTrace {
    cache_key: String,
    entity_kind: String,
    requested_mbid: String,
    request_url: String,
    status: u16,
    fetched_at_ms: i64,
    body_bytes: usize,
    body: String,
}

#[cfg(feature = "musicbrainz")]
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshSummary {
    requests_made: u64,
    cache_hits: u64,
    albums_updated: u64,
    albums_skipped: u64,
    albums_failed: u64,
}

fn parse_album_id(
    library: &ritornel_engine::LibraryStore,
    raw: &str,
) -> Result<ReleaseId, RpcError> {
    if let Ok(rel) = raw.parse::<ReleaseId>() {
        return Ok(rel);
    }
    if let Ok(group) = raw.parse::<ReleaseGroupId>() {
        return library
            .resolve_display_release(group)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no album has that ID"));
    }
    Err(RpcError::new(
        ErrorCode::Invalid,
        "albumId must be a release or release group ID",
    ))
}

fn require_hub_session(
    core: &Core,
    session: &Session,
    method: &str,
    needs: &[Permission],
) -> Result<(), RpcError> {
    if session.peer().is_some() && session.is_closed() {
        return Err(RpcError::new(
            ErrorCode::Unavailable,
            "the session has closed",
        ));
    }
    if !session.greeted() {
        return Err(
            RpcError::new(ErrorCode::Invalid, "the first call is server.hello")
                .with_reason(ErrorReason::HelloRequired),
        );
    }
    if session.peer().is_some() {
        return Err(RpcError::new(
            ErrorCode::Forbidden,
            format!("{method} is not a call a satellite's link carries"),
        ));
    }
    if !session.has_all(needs) {
        let missing: Vec<&str> = needs
            .iter()
            .filter(|perm| !session.has(perm))
            .map(|perm| perm.as_str())
            .collect();
        return Err(RpcError::new(
            ErrorCode::Forbidden,
            format!("{method} requires {}", missing.join(", ")),
        ));
    }
    if core.uplink().is_some() {
        return Err(RpcError::new(
            ErrorCode::Unsupported,
            "credits calls run on the library hub",
        )
        .with_reason(ErrorReason::HubOnly));
    }
    Ok(())
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params.unwrap_or_else(|| json!({}));
    serde_json::from_value(value)
        .map_err(|error| RpcError::new(ErrorCode::Invalid, format!("invalid parameters: {error}")))
}

impl Core {
    /// Handles provisional credits RPC methods without modifying the versioned
    /// contract table.
    pub(crate) fn dispatch_credits(
        &self,
        session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        match method {
            METHOD_REFRESH => {
                require_hub_session(self, session, method, &[Permission::ServerManage])?;
                let parsed: RefreshParams = parse_params(params)?;
                self.credits_refresh(session, parsed)
            }
            METHOD_ALBUM => {
                require_hub_session(self, session, method, &[Permission::LibraryRead])?;
                let parsed: AlbumCreditsParams = parse_params(params)?;
                self.credits_album(parsed)
            }
            METHOD_CONTRIBUTOR => {
                require_hub_session(self, session, method, &[Permission::LibraryRead])?;
                let parsed: ContributorCreditsParams = parse_params(params)?;
                self.credits_contributor(parsed)
            }
            _ => Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server has no such method",
            )),
        }
    }

    fn credits_refresh(&self, session: &Session, params: RefreshParams) -> Result<Value, RpcError> {
        let show_paths = session.has(&Permission::FoldersManage);
        let fp_bytes = serde_json::to_vec(&json!({
            "albumId": params.album_id,
            "force": params.force,
        }))
        .map_err(|_| RpcError::new(ErrorCode::Internal, "cannot hash request"))?;
        let command = Command {
            id: params.command_id.into(),
            fingerprint: Fingerprint::of(METHOD_REFRESH, &fp_bytes),
        };

        let existing = self
            .with_stores(|stores| stores.server().job_of_command(command))
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "server is stopping"))?
            .map_err(|e| match e {
                ritornel_engine::Error::CommandMismatch { .. } => RpcError::new(
                    ErrorCode::IdempotencyMismatch,
                    "this commandId was already used with different parameters",
                ),
                other => RpcError::new(ErrorCode::Internal, other.to_string()),
            })?;
        if let Some(job) = existing {
            return Ok(json!({
                "receipt": Receipt::accepted(params.command_id, None),
                "job": job_for(&job, show_paths),
            }));
        }

        if !self.services.musicbrainz_credits {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "MusicBrainz album credits lookups (https://musicbrainz.org/ws/2/) are off: \
                 set musicbrainz_credits = true in config.toml or pass --musicbrainz-credits",
            )
            .with_reason(ErrorReason::LookupsOff));
        }

        #[cfg(not(feature = "musicbrainz"))]
        {
            Err(RpcError::not_built("MusicBrainz"))
        }

        #[cfg(feature = "musicbrainz")]
        {
            if self.services.musicbrainz.is_none() {
                return Err(RpcError::not_built("MusicBrainz"));
            }
            let release_id = self
                .with_library(|_, library| match params.album_id.as_deref() {
                    Some(raw) => {
                        let rel = parse_album_id(library, raw)?;
                        let exists = library
                            .album_credit_target(rel)
                            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?
                            .is_some();
                        if !exists {
                            return Err(RpcError::new(ErrorCode::NotFound, "no album has that ID"));
                        }
                        Ok(Some(rel))
                    }
                    None => Ok(None),
                })
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Unavailable,
                        "this server holds no library: create one with library.create",
                    )
                    .with_reason(ErrorReason::NoLibrary)
                })??;

            let job_params = RefreshJobParams {
                release_id,
                force: params.force,
            };
            let params_json = serde_json::to_string(&job_params)
                .map_err(|_| RpcError::new(ErrorCode::Internal, "cannot encode job params"))?;
            let dedupe_key = match release_id {
                Some(id) => format!("album:{id}"),
                None => "library".to_owned(),
            };
            let target_id: Id = self.server_id();
            let (job, _) = self
                .with_stores(|stores| {
                    stores.server().start_job(
                        command,
                        METHOD_REFRESH,
                        NewJob {
                            kind: CREDITS_JOB,
                            dedupe_key,
                            target_kind: "server",
                            target: target_id,
                            params_json,
                            session: session.public_id(),
                        },
                    )
                })
                .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "server is stopping"))?
                .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;

            self.publish_job(&job);
            self.jobs().wake();
            Ok(json!({
                "receipt": Receipt::accepted(params.command_id, None),
                "job": job_for(&job, show_paths),
            }))
        }
    }

    fn credits_album(&self, params: AlbumCreditsParams) -> Result<Value, RpcError> {
        let (target, local_links) = self
            .with_library(|_, library| {
                let release_id = parse_album_id(library, &params.album_id)?;
                let target = library
                    .album_credit_target(release_id)
                    .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?
                    .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no album has that ID"))?;
                let cache = self.credits_store().snapshot();
                let current_fp = target.target_fingerprint();
                let cached = cache.albums.get(&release_id.to_string()).cloned();
                let mut links: BTreeMap<String, ArtistId> = BTreeMap::new();
                if let Some(ref album) = cached
                    && album.target_fingerprint == current_fp
                {
                    for credit in &album.credits {
                        if !links.contains_key(&credit.provider_artist_id)
                            && let Ok(Some((artist_id, _))) =
                                library.local_artist_by_mbid(&credit.provider_artist_id)
                        {
                            links.insert(credit.provider_artist_id.clone(), artist_id);
                        }
                    }
                }
                Ok::<_, RpcError>((target, (cache, cached, links)))
            })
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::Unavailable,
                    "this server holds no library: create one with library.create",
                )
                .with_reason(ErrorReason::NoLibrary)
            })??;

        let (cache, cached, links) = local_links;
        let current_fp = target.target_fingerprint();
        match cached {
            Some(album) if album.target_fingerprint == current_fp => {
                let rows: Vec<AlbumCreditRow> = album
                    .credits
                    .iter()
                    .cloned()
                    .map(|credit| {
                        let local_artist_id = links.get(&credit.provider_artist_id).copied();
                        AlbumCreditRow {
                            credit,
                            local_artist_id,
                        }
                    })
                    .collect();
                let trace: Vec<ReplyTrace> = if params.include_trace {
                    collect_trace_replies(&cache, &target, &album)
                } else {
                    Vec::new()
                };
                Ok(json!({
                    "status": "ready",
                    "releaseId": target.release_id,
                    "releaseGroupId": target.release_group_id,
                    "title": target.title,
                    "artistText": target.artist_text,
                    "year": target.year,
                    "target": target,
                    "targetFingerprint": current_fp,
                    "canonicalReleaseMbid": album.canonical_release_mbid,
                    "sourceTitle": album.source_title,
                    "sourceTracks": album.source_tracks,
                    "credits": rows,
                    "fetchedAtMs": album.fetched_at_ms,
                    "notes": album.notes,
                    "trace": trace,
                }))
            }
            Some(_) => Ok(json!({
                "status": "stale",
                "releaseId": target.release_id,
                "releaseGroupId": target.release_group_id,
                "title": target.title,
                "artistText": target.artist_text,
                "year": target.year,
                "target": target,
                "targetFingerprint": current_fp,
                "canonicalReleaseMbid": Value::Null,
                "sourceTitle": Value::Null,
                "sourceTracks": [],
                "credits": [],
                "fetchedAtMs": Value::Null,
                "notes": ["album edition or track mapping changed since last credits lookup"],
                "trace": [],
            })),
            None => Ok(json!({
                "status": "not_fetched",
                "releaseId": target.release_id,
                "releaseGroupId": target.release_group_id,
                "title": target.title,
                "artistText": target.artist_text,
                "year": target.year,
                "target": target,
                "targetFingerprint": current_fp,
                "canonicalReleaseMbid": Value::Null,
                "sourceTitle": Value::Null,
                "sourceTracks": [],
                "credits": [],
                "fetchedAtMs": Value::Null,
                "notes": [],
                "trace": [],
            })),
        }
    }

    fn credits_contributor(&self, params: ContributorCreditsParams) -> Result<Value, RpcError> {
        let Some(provider_artist_id) = normalize_contributor_mbid(&params.contributor_id) else {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "contributorId must be a MusicBrainz artist UUID (optionally prefixed with musicbrainz:)",
            ));
        };
        let role_filter = match params.role.as_deref() {
            Some(raw) => Some(RoleFilter::parse(raw).ok_or_else(|| {
                RpcError::new(
                    ErrorCode::Invalid,
                    format!("unrecognized role filter: {raw}"),
                )
            })?),
            None => None,
        };

        let (targets, local_artist) = self
            .with_library(|_, library| {
                let targets = library
                    .all_album_credit_targets()
                    .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
                let local_artist = library
                    .local_artist_by_mbid(&provider_artist_id)
                    .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map(|(artist_id, name)| LocalArtistLink { artist_id, name });
                Ok::<_, RpcError>((targets, local_artist))
            })
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::Unavailable,
                    "this server holds no library: create one with library.create",
                )
                .with_reason(ErrorReason::NoLibrary)
            })??;

        let cache = self.credits_store().snapshot();
        let pairs: Vec<(&AlbumLookupTarget, &AlbumCredits)> = targets
            .iter()
            .filter_map(|target| {
                cache
                    .albums
                    .get(&target.release_id.to_string())
                    .map(|album| (target, album))
            })
            .collect();
        let matches: Vec<ContributorAlbumMatch> =
            albums_for_contributor(pairs, &provider_artist_id, role_filter);

        Ok(json!({
            "contributorId": format!("musicbrainz:{provider_artist_id}"),
            "providerArtistId": provider_artist_id,
            "role": params.role,
            "localArtist": local_artist,
            "albums": matches,
        }))
    }
}

fn collect_trace_replies(
    cache: &CreditsCache,
    target: &AlbumLookupTarget,
    album: &AlbumCredits,
) -> Vec<ReplyTrace> {
    let mut keys: Vec<String> = Vec::new();
    if let Some(rel) = &target.release_mbid {
        for (k, v) in &cache.replies {
            if v.entity_kind == "release" && v.requested_mbid == *rel {
                keys.push(k.clone());
            }
        }
    }
    for src in album.credits.iter().flat_map(|c| c.sources.iter()) {
        for (k, v) in &cache.replies {
            if v.entity_kind == src.entity_kind
                && v.requested_mbid == src.entity_mbid
                && !keys.contains(k)
            {
                keys.push(k.clone());
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|key| {
            let entry = cache.replies.get(&key)?;
            Some(ReplyTrace {
                cache_key: key,
                entity_kind: entry.entity_kind.clone(),
                requested_mbid: entry.requested_mbid.clone(),
                request_url: entry.request_url.clone(),
                status: entry.status,
                fetched_at_ms: entry.fetched_at_ms,
                body_bytes: entry.body.len(),
                body: entry.body.clone(),
            })
        })
        .collect()
}

/// Runs a claimed `credits.refresh` job on the server's job worker thread.
#[cfg(not(feature = "musicbrainz"))]
pub(crate) fn run_job(core: &Core, job: ritornel_engine::Job, _shutdown: &Arc<AtomicBool>) {
    let ended = core.with_stores(|stores| {
        stores.server().finish_job(
            job.id,
            ritornel_engine::JobState::Failed,
            Some("this server was built without MusicBrainz".to_owned()),
        )
    });
    if let Some(Ok(ended)) = ended {
        core.publish_job(&ended);
    }
}

/// Runs a claimed `credits.refresh` job on the server's job worker thread.
#[cfg(feature = "musicbrainz")]
pub(crate) fn run_job(core: &Core, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use ritornel_engine::{
        Progress, missing_work_mbids_in_recording, missing_work_mbids_in_release,
        project_recording_credits, project_release_credits,
    };
    use ritornel_musicbrainz::{
        RECORDING_CREDITS_INCLUDES, RELEASE_CREDITS_INCLUDES, WORK_CREDITS_INCLUDES,
    };

    let finish = |state: JobState, error: Option<String>| {
        if let Some(Ok(ended)) =
            core.with_stores(|stores| stores.server().finish_job(job.id, state, error))
        {
            core.publish_job(&ended);
        }
    };

    if !core.services.musicbrainz_credits {
        finish(
            JobState::Failed,
            Some("MusicBrainz album credits lookups are disabled".to_owned()),
        );
        return;
    }
    let Some(mb) = core.services.musicbrainz.clone() else {
        finish(
            JobState::Failed,
            Some("this server was built without MusicBrainz".to_owned()),
        );
        return;
    };
    let Some(runtime) = core.runtime() else {
        finish(
            JobState::Failed,
            Some("server async runtime is unavailable".to_owned()),
        );
        return;
    };
    let params: RefreshJobParams = match serde_json::from_str(&job.params_json) {
        Ok(parsed) => parsed,
        Err(error) => {
            finish(
                JobState::Failed,
                Some(format!("invalid credits job parameters: {error}")),
            );
            return;
        }
    };
    let cancel_handle =
        match core.with_stores(|stores| stores.server().job_cancel(job.id, Arc::clone(shutdown))) {
            Some(Ok(handle)) => handle,
            Some(Err(error)) => {
                finish(JobState::Failed, Some(error.to_string()));
                return;
            }
            None => return,
        };

    let targets = match core.with_library(|_, library| match params.release_id {
        Some(rel) => Ok(library.album_credit_target(rel)?.into_iter().collect()),
        None => library.all_album_credit_targets(),
    }) {
        Some(Ok(targets)) => targets,
        Some(Err(error)) => {
            finish(JobState::Failed, Some(error.to_string()));
            return;
        }
        None => {
            finish(
                JobState::Failed,
                Some("this server holds no library".to_owned()),
            );
            return;
        }
    };

    let total = i64::try_from(targets.len()).unwrap_or(i64::MAX);
    let mut progress = Progress {
        total: Some(total),
        label: Some("Resolving album credit targets".to_owned()),
        ..Progress::default()
    };
    if let Some(Ok(saved)) =
        core.with_stores(|stores| stores.server().save_progress(job.id, progress.clone()))
    {
        core.publish_job(&saved);
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let watch_done = Arc::new(AtomicBool::new(false));
    let cancel_watcher = {
        let cancel_flag = Arc::clone(&cancel_flag);
        let watch_done = Arc::clone(&watch_done);
        let cancel_handle = cancel_handle.clone();
        runtime.spawn(async move {
            while !watch_done.load(Ordering::SeqCst) {
                if cancel_handle.stopped().is_some() {
                    cancel_flag.store(true, Ordering::SeqCst);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
    };

    let mut summary = RefreshSummary::default();
    let mut failed_items: Vec<(String, String)> = Vec::new();
    let mut canceled = false;

    for (idx, target) in targets.iter().enumerate() {
        if cancel_handle.stopped().is_some() || cancel_flag.load(Ordering::SeqCst) {
            canceled = true;
            break;
        }
        let title_label = target
            .title
            .clone()
            .unwrap_or_else(|| target.release_id.to_string());
        progress.label = Some(format!("Looking up credits for {title_label}"));
        if let Some(Ok(saved)) =
            core.with_stores(|stores| stores.server().save_progress(job.id, progress.clone()))
        {
            core.publish_job(&saved);
        }

        let mut staged_replies: Vec<(String, CachedReply)> = Vec::new();
        let now_ms = core.now_ms();
        let projected = if let Some(ref rel_mbid) = target.release_mbid {
            let cache_key = format!("release:{rel_mbid}:{RELEASE_CREDITS_INCLUDES}");
            let cached = (!params.force)
                .then(|| core.credits_store().cached_reply(&cache_key))
                .flatten();
            let reply = if let Some(hit) = cached {
                summary.cache_hits += 1;
                Ok(hit)
            } else {
                let url = match mb.release_credits_url(rel_mbid) {
                    Ok(u) => u,
                    Err(e) => {
                        summary.albums_failed += 1;
                        progress.failed += 1;
                        failed_items.push((target.release_id.to_string(), e.to_string()));
                        continue;
                    }
                };
                match runtime.block_on(mb.release_credits(rel_mbid, &cancel_flag)) {
                    Ok(raw) => {
                        summary.requests_made += 1;
                        progress.bytes += i64::try_from(raw.body.len()).unwrap_or(0);
                        let entry = CachedReply {
                            provider: "musicbrainz".to_owned(),
                            entity_kind: "release".to_owned(),
                            requested_mbid: rel_mbid.clone(),
                            request_url: url,
                            status: raw.status,
                            fetched_at_ms: now_ms,
                            body: raw.body,
                        };
                        staged_replies.push((cache_key, entry.clone()));
                        Ok(entry)
                    }
                    Err(error) => Err(error.to_string()),
                }
            };

            match reply {
                Ok(rel_entry) if rel_entry.status == 200 => {
                    match missing_work_mbids_in_release(&rel_entry.body) {
                        Ok(missing_works) => {
                            let mut extra_works = BTreeMap::new();
                            let mut work_err: Option<String> = None;
                            for work_mbid in missing_works {
                                if cancel_handle.stopped().is_some()
                                    || cancel_flag.load(Ordering::SeqCst)
                                {
                                    canceled = true;
                                    break;
                                }
                                let wkey = format!("work:{work_mbid}:{WORK_CREDITS_INCLUDES}");
                                let whit = (!params.force)
                                    .then(|| core.credits_store().cached_reply(&wkey))
                                    .flatten();
                                if let Some(hit) = whit {
                                    summary.cache_hits += 1;
                                    if hit.status == 200 {
                                        extra_works.insert(work_mbid, hit.body);
                                    }
                                    continue;
                                }
                                let wurl = match mb.work_credits_url(&work_mbid) {
                                    Ok(u) => u,
                                    Err(e) => {
                                        work_err = Some(e.to_string());
                                        break;
                                    }
                                };
                                match runtime.block_on(mb.work_credits(&work_mbid, &cancel_flag)) {
                                    Ok(wraw) => {
                                        summary.requests_made += 1;
                                        progress.bytes +=
                                            i64::try_from(wraw.body.len()).unwrap_or(0);
                                        let wentry = CachedReply {
                                            provider: "musicbrainz".to_owned(),
                                            entity_kind: "work".to_owned(),
                                            requested_mbid: work_mbid.clone(),
                                            request_url: wurl,
                                            status: wraw.status,
                                            fetched_at_ms: now_ms,
                                            body: wraw.body.clone(),
                                        };
                                        staged_replies.push((wkey, wentry));
                                        if wraw.status == 200 {
                                            extra_works.insert(work_mbid, wraw.body);
                                        }
                                    }
                                    Err(error) => {
                                        work_err = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                            if canceled {
                                break;
                            }
                            if let Some(err) = work_err {
                                Err(err)
                            } else {
                                project_release_credits(
                                    target,
                                    &rel_entry.body,
                                    &extra_works,
                                    rel_entry.fetched_at_ms,
                                )
                                .map(Some)
                                .map_err(|e| e.to_string())
                            }
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
                Ok(rel_entry) if rel_entry.status == 404 => Ok(None),
                Ok(rel_entry) => Err(format!(
                    "MusicBrainz returned HTTP {} for release {rel_mbid}",
                    rel_entry.status
                )),
                Err(error) => Err(error),
            }
        } else if !target.release_mbid_conflict {
            let distinct_recs: Vec<String> = {
                let mut set = std::collections::BTreeSet::new();
                for t in &target.tracks {
                    if let Some(rec) = &t.recording_mbid {
                        set.insert(rec.clone());
                    }
                }
                set.into_iter().collect()
            };
            if distinct_recs.is_empty() {
                Ok(None)
            } else {
                let mut rec_bodies = BTreeMap::new();
                let mut extra_works = BTreeMap::new();
                let mut rec_err: Option<String> = None;
                for rec_mbid in distinct_recs {
                    if cancel_handle.stopped().is_some() || cancel_flag.load(Ordering::SeqCst) {
                        canceled = true;
                        break;
                    }
                    let rkey = format!("recording:{rec_mbid}:{RECORDING_CREDITS_INCLUDES}");
                    let rhit = (!params.force)
                        .then(|| core.credits_store().cached_reply(&rkey))
                        .flatten();
                    let rentry = if let Some(hit) = rhit {
                        summary.cache_hits += 1;
                        hit
                    } else {
                        let rurl = match mb.recording_credits_url(&rec_mbid) {
                            Ok(u) => u,
                            Err(e) => {
                                rec_err = Some(e.to_string());
                                break;
                            }
                        };
                        match runtime.block_on(mb.recording_credits(&rec_mbid, &cancel_flag)) {
                            Ok(raw) => {
                                summary.requests_made += 1;
                                progress.bytes += i64::try_from(raw.body.len()).unwrap_or(0);
                                let entry = CachedReply {
                                    provider: "musicbrainz".to_owned(),
                                    entity_kind: "recording".to_owned(),
                                    requested_mbid: rec_mbid.clone(),
                                    request_url: rurl,
                                    status: raw.status,
                                    fetched_at_ms: now_ms,
                                    body: raw.body,
                                };
                                staged_replies.push((rkey, entry.clone()));
                                entry
                            }
                            Err(e) => {
                                rec_err = Some(e.to_string());
                                break;
                            }
                        }
                    };
                    if rentry.status == 200 {
                        if let Ok(missing_works) = missing_work_mbids_in_recording(&rentry.body) {
                            for work_mbid in missing_works {
                                if extra_works.contains_key(&work_mbid) {
                                    continue;
                                }
                                if cancel_handle.stopped().is_some()
                                    || cancel_flag.load(Ordering::SeqCst)
                                {
                                    canceled = true;
                                    break;
                                }
                                let wkey = format!("work:{work_mbid}:{WORK_CREDITS_INCLUDES}");
                                if let Some(hit) = (!params.force)
                                    .then(|| core.credits_store().cached_reply(&wkey))
                                    .flatten()
                                {
                                    summary.cache_hits += 1;
                                    if hit.status == 200 {
                                        extra_works.insert(work_mbid, hit.body);
                                    }
                                    continue;
                                }
                                if let Ok(wurl) = mb.work_credits_url(&work_mbid)
                                    && let Ok(wraw) =
                                        runtime.block_on(mb.work_credits(&work_mbid, &cancel_flag))
                                {
                                    summary.requests_made += 1;
                                    progress.bytes += i64::try_from(wraw.body.len()).unwrap_or(0);
                                    let wentry = CachedReply {
                                        provider: "musicbrainz".to_owned(),
                                        entity_kind: "work".to_owned(),
                                        requested_mbid: work_mbid.clone(),
                                        request_url: wurl,
                                        status: wraw.status,
                                        fetched_at_ms: now_ms,
                                        body: wraw.body.clone(),
                                    };
                                    staged_replies.push((wkey, wentry));
                                    if wraw.status == 200 {
                                        extra_works.insert(work_mbid, wraw.body);
                                    }
                                }
                            }
                        }
                        if canceled {
                            break;
                        }
                        rec_bodies.insert(rec_mbid, rentry.body);
                    }
                }
                if canceled {
                    break;
                }
                if let Some(err) = rec_err {
                    Err(err)
                } else if rec_bodies.is_empty() {
                    Ok(None)
                } else {
                    project_recording_credits(target, &rec_bodies, &extra_works, now_ms)
                        .map(Some)
                        .map_err(|e| e.to_string())
                }
            }
        } else {
            Ok(None)
        };

        if cancel_handle.stopped().is_some() || cancel_flag.load(Ordering::SeqCst) {
            canceled = true;
            break;
        }

        match projected {
            Ok(Some(album_credits)) => {
                // Re-check effective target and cancellation immediately before publishing.
                let still_matches = core
                    .with_library(|_, library| {
                        Ok::<_, ritornel_engine::Error>(
                            library
                                .album_credit_target(target.release_id)?
                                .is_some_and(|now| {
                                    now.target_fingerprint() == album_credits.target_fingerprint
                                }),
                        )
                    })
                    .and_then(Result::ok)
                    .unwrap_or(false);
                if cancel_handle.stopped().is_some() || cancel_flag.load(Ordering::SeqCst) {
                    canceled = true;
                    break;
                }
                if still_matches {
                    if let Err(err) = core
                        .credits_store()
                        .publish_album(staged_replies, album_credits)
                    {
                        summary.albums_failed += 1;
                        progress.failed += 1;
                        failed_items.push((target.release_id.to_string(), err));
                    } else {
                        summary.albums_updated += 1;
                    }
                } else {
                    summary.albums_skipped += 1;
                    progress.skipped += 1;
                }
            }
            Ok(None) => {
                summary.albums_skipped += 1;
                progress.skipped += 1;
            }
            Err(error) => {
                if cancel_handle.stopped().is_some() || cancel_flag.load(Ordering::SeqCst) {
                    canceled = true;
                    break;
                }
                summary.albums_failed += 1;
                progress.failed += 1;
                failed_items.push((target.release_id.to_string(), error));
            }
        }

        progress.done = i64::try_from(idx + 1).unwrap_or(i64::MAX);
        progress.step = progress.done;
        progress.checkpoint_json = serde_json::to_string(&summary).ok();
        if let Some(Ok(saved)) =
            core.with_stores(|stores| stores.server().save_progress(job.id, progress.clone()))
        {
            core.publish_job(&saved);
        }
    }

    watch_done.store(true, Ordering::SeqCst);
    cancel_watcher.abort();

    if !failed_items.is_empty() {
        let items: Vec<(String, &'static str, String)> = failed_items
            .iter()
            .map(|(item_ref, reason)| {
                (
                    item_ref.clone(),
                    "failed",
                    json!({ "error": reason }).to_string(),
                )
            })
            .collect();
        let _ = core.with_stores(|stores| stores.server().add_job_items(job.id, items));
    }

    progress.checkpoint_json = serde_json::to_string(&summary).ok();
    progress.label = None;
    let _ = core.with_stores(|stores| stores.server().save_progress(job.id, progress));

    if canceled || cancel_handle.stopped().is_some() {
        finish(JobState::Canceled, None);
    } else if summary.albums_failed > 0 && summary.albums_updated == 0 {
        let first_err = failed_items
            .first()
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| "all credit lookups failed".to_owned());
        finish(JobState::Failed, Some(first_err));
    } else {
        finish(JobState::Succeeded, None);
    }
}

#[cfg(all(test, feature = "musicbrainz"))]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ritornel_client::Client;
    use ritornel_contract::methods::{
        AlbumsList, JobsCancel, JobsGet, LibraryCreate, LibraryScan, SourcesAdd,
    };
    use ritornel_contract::{
        AlbumRef, CONTRACT_VERSION, ClientKind, CommandId, ErrorCode, ErrorReason, HelloParams, Id,
        JobCancelParams, JobGetParams, JobState, LibraryCreateParams, ListParams,
        MIN_CONTRACT_VERSION, ScanStartParams, SourcesAddParams, TokenRole,
    };
    use ritornel_engine::{OsEntropy, SystemClock};
    use ritornel_musicbrainz::fake::FakeMusicBrainz;
    use serde_json::json;

    use crate::{Bounds, HeldDir, Listen, Run, Server};

    async fn connect(server: &Server) -> Client {
        let (tx, rx) = server.connect_in_memory(TokenRole::Owner);
        let client = Client::over_memory(tx, rx);
        client
            .hello(&HelloParams {
                presence: None,
                name: "credits-test".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        client
    }

    async fn wait_job(client: &Client, job_id: ritornel_contract::JobId) -> ritornel_contract::Job {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let detail = client
                .call::<JobsGet>(&JobGetParams { job_id })
                .await
                .unwrap();
            if detail.job.state.ended() {
                return detail.job;
            }
            assert!(Instant::now() < deadline, "job {job_id} never finished");
            // sleep: polling job state over in-memory client until terminal state
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn copy_fixture(dst_dir: &Path) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.flac");
        std::fs::copy(src, dst_dir.join("02-paper-kites.flac")).unwrap();
    }

    #[tokio::test]
    async fn credits_job_requires_opt_in_persists_offline_and_cancels_cleanly() {
        let scratch = tempfile::Builder::new()
            .prefix("ritornel-credits-test-")
            .tempdir()
            .unwrap();
        let data_dir = scratch.path().join("data");
        let music_dir = scratch.path().join("music");
        std::fs::create_dir_all(&music_dir).unwrap();
        copy_fixture(&music_dir);

        let fake = FakeMusicBrainz::start();
        let rel_mbid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let rec_mbid = "11111111-2222-4333-8444-555555555555";
        let producer_mbid = "40000000-0000-4000-8000-000000000001";
        let mixer_mbid = "40000000-0000-4000-8000-000000000002";
        let release_json = json!({
            "id": rel_mbid,
            "title": "Tin Weather",
            "relations": [],
            "media": [{
                "position": 1,
                "tracks": [{
                    "position": 2,
                    "title": "Paper Kites",
                    "recording": {
                        "id": rec_mbid,
                        "title": "Paper Kites",
                        "relations": [
                            {
                                "type": "producer",
                                "type-id": "5c0ceac3-feb4-41f0-868d-dc06f6e27fc0",
                                "target-type": "artist",
                                "direction": "backward",
                                "artist": { "id": producer_mbid, "name": "Alice North", "type": "Person" }
                            },
                            {
                                "type": "mix",
                                "type-id": "3e3102e1-1896-4f50-b5b2-dd9824e46efe",
                                "target-type": "artist",
                                "direction": "backward",
                                "artist": { "id": mixer_mbid, "name": "Bob South", "type": "Person" }
                            }
                        ]
                    }
                }]
            }]
        })
        .to_string();
        fake.reply_entity("release", rel_mbid, 200, &release_json);

        // 1. Off by default: credits.refresh is refused with LookupsOff naming musicbrainz.org.
        let held = HeldDir::take(data_dir.clone()).unwrap();
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                musicbrainz_url: Some(fake.base_url()),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let client = connect(&server).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: CommandId::from(Id::from_bytes([1; 16])),
            })
            .await
            .unwrap();
        let added = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: CommandId::from(Id::from_bytes([2; 16])),
                name: "music".to_owned(),
                path: music_dir.to_string_lossy().into_owned(),
            })
            .await
            .unwrap();
        let scan = client
            .call::<LibraryScan>(&ScanStartParams {
                command_id: CommandId::from(Id::from_bytes([3; 16])),
                source_id: added.source.source_id,
            })
            .await
            .unwrap();
        assert_eq!(
            wait_job(&client, scan.job.job_id).await.state,
            JobState::Succeeded
        );

        let denied = client
            .call_raw(
                "credits.refresh",
                json!({ "commandId": CommandId::from(Id::from_bytes([4; 16])) }),
            )
            .await
            .unwrap_err();
        match denied {
            ritornel_client::Error::Call(rpc) => {
                assert_eq!(rpc.data.code, ErrorCode::Unavailable);
                assert_eq!(rpc.reason(), Some(ErrorReason::LookupsOff));
                assert!(rpc.message.contains("https://musicbrainz.org/ws/2/"));
            }
            other => panic!("expected Call error, got {other:?}"),
        }
        let albums = client
            .call::<AlbumsList>(&ListParams::default())
            .await
            .unwrap();
        assert_eq!(albums.items.len(), 1);
        let release_id = match albums.items[0].album {
            AlbumRef::Release { id } => id.to_string(),
            AlbumRef::ReleaseGroup { id } => id.to_string(),
        };
        drop(client);
        server.stop().await.unwrap();

        // 2. Mid-flight cancellation leaves nothing half-published.
        fake.delay_entity("release", rel_mbid, Duration::from_millis(500));
        let held = HeldDir::take(data_dir.clone()).unwrap();
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                musicbrainz_url: Some(fake.base_url()),
                musicbrainz_credits: true,
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let client = connect(&server).await;
        let started = client
            .call_raw(
                "credits.refresh",
                json!({ "commandId": CommandId::from(Id::from_bytes([5; 16])) }),
            )
            .await
            .unwrap();
        let cancel_job_id: ritornel_contract::JobId =
            serde_json::from_value(started["job"]["jobId"].clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while fake.seen().is_empty() {
            assert!(Instant::now() < deadline, "request never hit fake server");
            // sleep: waiting for delayed fake MusicBrainz request to start before canceling
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client
            .call::<JobsCancel>(&JobCancelParams {
                command_id: CommandId::from(Id::from_bytes([6; 16])),
                job_id: cancel_job_id,
            })
            .await
            .unwrap();
        assert_eq!(
            wait_job(&client, cancel_job_id).await.state,
            JobState::Canceled
        );
        let after_cancel = client
            .call_raw("credits.album", json!({ "albumId": release_id }))
            .await
            .unwrap();
        assert_eq!(after_cancel["status"], "not_fetched");
        assert!(after_cancel["credits"].as_array().unwrap().is_empty());

        // 3. Full run succeeds, replays receipt idempotently, and answers album & contributor reads.
        fake.delay_entity("release", rel_mbid, Duration::ZERO);
        let cmd_id = CommandId::from(Id::from_bytes([7; 16]));
        let started = client
            .call_raw("credits.refresh", json!({ "commandId": cmd_id }))
            .await
            .unwrap();
        let replayed = client
            .call_raw("credits.refresh", json!({ "commandId": cmd_id }))
            .await
            .unwrap();
        assert_eq!(started["job"]["jobId"], replayed["job"]["jobId"]);
        let job_id: ritornel_contract::JobId =
            serde_json::from_value(started["job"]["jobId"].clone()).unwrap();
        assert_eq!(wait_job(&client, job_id).await.state, JobState::Succeeded);

        let album_res = client
            .call_raw(
                "credits.album",
                json!({ "albumId": release_id, "includeTrace": true }),
            )
            .await
            .unwrap();
        assert_eq!(album_res["status"], "ready");
        assert_eq!(album_res["credits"].as_array().unwrap().len(), 2);
        assert_eq!(album_res["trace"].as_array().unwrap().len(), 1);

        let prod_res = client
            .call_raw(
                "credits.contributor",
                json!({ "contributorId": producer_mbid, "role": "production" }),
            )
            .await
            .unwrap();
        assert_eq!(prod_res["albums"].as_array().unwrap().len(), 1);
        let mixer_prod_res = client
            .call_raw(
                "credits.contributor",
                json!({ "contributorId": mixer_mbid, "role": "production" }),
            )
            .await
            .unwrap();
        assert!(mixer_prod_res["albums"].as_array().unwrap().is_empty());
        drop(client);
        server.stop().await.unwrap();

        // 4. Offline restart (unreachable URL, opt-in off): cached reads still answer locally.
        let held = HeldDir::take(data_dir).unwrap();
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                musicbrainz_url: Some("http://127.0.0.1:1/ws/2/".to_owned()),
                musicbrainz_credits: false,
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let client = connect(&server).await;
        let offline_album = client
            .call_raw("credits.album", json!({ "albumId": release_id }))
            .await
            .unwrap();
        assert_eq!(offline_album["status"], "ready");
        assert_eq!(offline_album["credits"].as_array().unwrap().len(), 2);
        let offline_contrib = client
            .call_raw(
                "credits.contributor",
                json!({ "contributorId": producer_mbid, "role": "production" }),
            )
            .await
            .unwrap();
        assert_eq!(offline_contrib["albums"].as_array().unwrap().len(), 1);
        drop(client);
        server.stop().await.unwrap();
    }
}
