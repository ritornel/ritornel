//! The manifest is the commit point for a generation and the intent to publish.
//! A terminal result takes precedence over a workspace left by a crash during cleanup.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    SCHEMA_VERSION, atomic_bytes, atomic_json, atomic_write, check_dir, create_dir, hash_file,
    invalid_data, read_json, remove_owned_stage_dir, sync_dir, validate_id, validate_relative,
};
use crate::platform::{is_non_dir_or_link_error, open_root_subdir, same_folder};

pub(crate) const MAX_RESULTS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WorkspaceState {
    Reading,
    Held,
    Publishing,
    SavedUnimported,
    Completed,
    Discarded,
    Interrupted,
    Failed,
}

impl WorkspaceState {
    pub(crate) fn can_transition(self, next: Self) -> bool {
        use WorkspaceState::*;
        matches!(
            (self, next),
            (Reading, Reading | Held | Publishing | Interrupted | Failed)
                | (Held, Reading | Held | Publishing | Discarded | Failed)
                | (Interrupted, Reading | Held | Discarded | Failed)
                | (Publishing, SavedUnimported | Completed | Held)
                | (SavedUnimported, Completed)
                | (Failed, Discarded)
        )
    }
}

fn default_flac_compression() -> String {
    "best".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_naming_template() -> String {
    "auto".to_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct FrozenPlan {
    pub(crate) library_id: String,
    pub(crate) destination_root: PathBuf,
    pub(crate) drive_key: String,
    pub(crate) disc_id: String,
    pub(crate) selected_edition: Option<String>,
    pub(crate) manual_metadata: Option<Value>,
    pub(crate) rip_mode: String,
    pub(crate) output_format: String,
    #[serde(default = "default_flac_compression")]
    pub(crate) flac_compression: String,
    pub(crate) gap_mode: String,
    #[serde(default = "default_true")]
    pub(crate) compute_replaygain: bool,
    pub(crate) deemphasize: bool,
    #[serde(default = "default_true")]
    pub(crate) write_cue: bool,
    #[serde(default = "default_true")]
    pub(crate) write_log: bool,
    #[serde(default)]
    pub(crate) strict_edges: bool,
    #[serde(default)]
    pub(crate) eject_after_rip: bool,
    #[serde(default = "default_naming_template")]
    pub(crate) naming_template: String,
    pub(crate) selected_tracks: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GenerationFiles {
    pub(crate) generation: u32,
    pub(crate) spool_len: u64,
    pub(crate) spool_blake3: String,
    pub(crate) evidence_len: u64,
    pub(crate) evidence_blake3: String,
    pub(crate) report_len: u64,
    pub(crate) report_blake3: String,
    pub(crate) cover_len: Option<u64>,
    pub(crate) cover_blake3: Option<String>,
    pub(crate) cover_mime: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArtifactHash {
    pub(crate) rel_path: String,
    pub(crate) size: u64,
    pub(crate) blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PublishTarget {
    pub(crate) stage_dir: PathBuf,
    pub(crate) destination_dir: PathBuf,
    pub(crate) expected_artifacts: Vec<ArtifactHash>,
    pub(crate) started_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WorkspaceManifest {
    pub(crate) schema_version: u32,
    pub(crate) rip_id: String,
    pub(crate) state: WorkspaceState,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    pub(crate) plan: FrozenPlan,
    pub(crate) active_generation: Option<GenerationFiles>,
    pub(crate) publish: Option<PublishTarget>,
    pub(crate) release_id: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct TerminalResult {
    pub(crate) schema_version: u32,
    pub(crate) rip_id: String,
    pub(crate) library_id: String,
    pub(crate) drive_key: String,
    pub(crate) disc_id: String,
    pub(crate) state: WorkspaceState,
    pub(crate) created_at: String,
    pub(crate) finished_at: String,
    pub(crate) destination_dir: Option<PathBuf>,
    pub(crate) release_id: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) summary: Option<Value>,
}

#[derive(Debug, Default)]
pub(crate) struct ReconcileReport {
    pub(crate) quarantined: Vec<PathBuf>,
    pub(crate) interrupted: Vec<String>,
    pub(crate) held: Vec<String>,
    pub(crate) saved_unimported: Vec<String>,
    pub(crate) promoted_to_saved_unimported: Vec<String>,
    pub(crate) reverted_to_held: Vec<String>,
    pub(crate) pending_publish: Vec<String>,
    pub(crate) failed: Vec<String>,
}

pub(crate) struct LoadedGeneration {
    pub(crate) spool: fs::File,
    pub(crate) evidence: Vec<u8>,
    pub(crate) report: Vec<u8>,
    pub(crate) cover: Option<(Vec<u8>, String)>,
}

impl WorkspaceManifest {
    fn transition(&mut self, next: WorkspaceState, now: &str) -> io::Result<()> {
        if !self.state.can_transition(next) {
            return Err(invalid_data("invalid rip state transition"));
        }
        self.state = next;
        self.updated_at = now.to_owned();
        Ok(())
    }

    fn target(&self) -> io::Result<&PublishTarget> {
        self.publish
            .as_ref()
            .ok_or_else(|| invalid_data("missing publication target"))
    }

    fn validate(&self, id: &str) -> io::Result<()> {
        use WorkspaceState::*;
        if self.schema_version != SCHEMA_VERSION
            || self.rip_id != id
            || matches!(self.state, Completed | Discarded)
            || (self.state == Held && self.active_generation.is_none())
            || self
                .active_generation
                .as_ref()
                .is_some_and(|g| g.generation == 0)
            || matches!(self.state, Publishing | SavedUnimported) != self.publish.is_some()
        {
            return Err(invalid_data("invalid rip manifest"));
        }
        if let Some(target) = &self.publish {
            target.validate(&self.plan.destination_root)?;
        }
        Ok(())
    }
}

fn verify(path: &Path, len: u64, hash: &str) -> io::Result<()> {
    let (size, digest) = hash_file(path)?;
    if size != len || digest != hash {
        return Err(invalid_data("rip file length or digest mismatch"));
    }
    Ok(())
}

impl PublishTarget {
    fn validate(&self, root: &Path) -> io::Result<()> {
        for dir in [&self.stage_dir, &self.destination_dir] {
            let rel = dir
                .strip_prefix(root)
                .map_err(|_| invalid_data("outside rip root"))?;
            if rel.as_os_str().is_empty()
                || !rel.components().all(|c| matches!(c, Component::Normal(_)))
            {
                return Err(invalid_data("invalid publication path"));
            }
        }
        if self.stage_dir.starts_with(&self.destination_dir)
            || self.destination_dir.starts_with(&self.stage_dir)
            || self.expected_artifacts.is_empty()
        {
            return Err(invalid_data("invalid publication target"));
        }
        let mut names = HashSet::new();
        for artifact in &self.expected_artifacts {
            validate_relative(&artifact.rel_path)?;
            if !names.insert(&artifact.rel_path) {
                return Err(invalid_data("duplicate rip artifact"));
            }
        }
        Ok(())
    }

    // A read failure (for example an unavailable volume) is not evidence that
    // the album is absent. Only a definite mismatch allows another publication.
    fn destination_matches(&self, root: &Path) -> io::Result<bool> {
        let opened = open_root_subdir(root)?;
        match self.verify_destination(root) {
            Ok(()) => Ok(true),
            Err(e) if is_non_dir_or_link_error(&e) => {
                // The volume could have disappeared while we read the album.
                if open_root_subdir(root)?.identity() != opened.identity() {
                    return Err(io::Error::other("rip root changed during verification"));
                }
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn verify_destination(&self, root: &Path) -> io::Result<()> {
        check_descendants(root, &self.destination_dir)?;
        self.verify_artifacts_in(&self.destination_dir)
    }

    fn verify_artifacts_in(&self, dir: &Path) -> io::Result<()> {
        for file in &self.expected_artifacts {
            let path = dir.join(&file.rel_path);
            check_descendants(dir, super::parent(&path)?)?;
            verify(&path, file.size, &file.blake3)?;
        }
        Ok(())
    }

    /// Verifies that `dir` holds ONLY the exact set of `expected_artifacts`
    /// (no extra regular files, no symlinks, no unexpected subdirectories) so
    /// markerless crash-window cleanup can never delete unrelated files.
    fn verify_exact_inventory(&self, dir: &Path) -> io::Result<()> {
        let mut expected = std::collections::BTreeSet::new();
        for file in &self.expected_artifacts {
            expected.insert(file.rel_path.clone());
        }
        let mut found = std::collections::BTreeSet::new();
        collect_inventory(dir, Path::new(""), &mut found)?;
        if found != expected {
            return Err(invalid_data("stage directory contains unexpected entries"));
        }
        Ok(())
    }

    // After a rename the stage name may be absent, reused, or even another
    // spelling of the saved directory on a case-insensitive volume.
    fn clean_stage(
        &self,
        root: &Path,
        id: &str,
        expected_library_id: &str,
        allow_markerless: bool,
    ) {
        let cleanup = || -> io::Result<()> {
            open_root_subdir(root)?;
            check_descendants(root, &self.stage_dir)?;
            match same_folder(&self.stage_dir, &self.destination_dir) {
                Ok(true) => return Err(invalid_data("stage aliases saved album")),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            match remove_owned_stage_dir(&self.stage_dir, id, expected_library_id) {
                Ok(()) => Ok(()),
                Err(err) if allow_markerless && err.kind() == io::ErrorKind::NotFound => {
                    // Crash window between removing `.ritornel-stage.json` and
                    // `rename_noreplace`: remove only if the stage directory
                    // exists, is a non-symlink `.ritornel-stage-` dir for this
                    // rip with no marker file, and matches every expected hash.
                    check_dir(&self.stage_dir)?;
                    match fs::symlink_metadata(self.stage_dir.join(super::STAGE_MARKER)) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        _ => return Err(invalid_data("unexpected stage marker state")),
                    }
                    let dir_name = super::name(&self.stage_dir)?;
                    if !is_stage_dir_name_for_rip(dir_name, id) {
                        return Err(invalid_data("stage directory name does not match rip"));
                    }
                    self.verify_exact_inventory(&self.stage_dir)?;
                    self.verify_artifacts_in(&self.stage_dir)?;
                    fs::remove_dir_all(&self.stage_dir)?;
                    sync_dir(super::parent(&self.stage_dir)?)
                }
                Err(err) => Err(err),
            }
        };
        if let Err(error) = cleanup()
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, %id, "leaving rip stage in place");
        }
    }
}

/// Walks a markerless stage directory recursively without following symlinks,
/// recording every regular file's slash-separated path and rejecting symlinks,
/// special files, and empty stray subdirectories.
fn collect_inventory(
    dir: &Path,
    prefix: &Path,
    found: &mut std::collections::BTreeSet<String>,
) -> io::Result<()> {
    let mut had_child = false;
    for entry in fs::read_dir(dir)? {
        had_child = true;
        let entry = entry?;
        let path = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid_data("non-utf8 entry in stage dir"))?;
        let meta = fs::symlink_metadata(&path)?;
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            prefix.join(&name)
        };
        if meta.file_type().is_symlink() {
            return Err(invalid_data("symlink inside markerless stage dir"));
        } else if meta.is_dir() {
            collect_inventory(&path, &rel, found)?;
        } else if meta.is_file() {
            let mut slash = String::new();
            for (i, comp) in rel.components().enumerate() {
                if i > 0 {
                    slash.push('/');
                }
                slash.push_str(&comp.as_os_str().to_string_lossy());
            }
            found.insert(slash);
        } else {
            return Err(invalid_data("special file inside markerless stage dir"));
        }
    }
    if !prefix.as_os_str().is_empty() && !had_child {
        return Err(invalid_data("empty stray subdirectory in stage dir"));
    }
    Ok(())
}

/// Returns whether `dir_name` matches either legacy `.ritornel-stage-<rip-id>`
/// or unique per-attempt `.ritornel-stage-<normalized-rip-id>-<hex>` created
/// by `ritornel_rip::write::stage_to_dir`.
fn is_stage_dir_name_for_rip(dir_name: &str, rip_id: &str) -> bool {
    let Some(rest) = dir_name.strip_prefix(".ritornel-stage-") else {
        return false;
    };
    if rest == rip_id {
        return true;
    }
    let normalized = rip_id.replace('_', "-");
    if rest == normalized {
        return true;
    }
    rest.strip_prefix(&normalized)
        .and_then(|tail| tail.strip_prefix('-'))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

// The caller has opened the root. Only the configured root may itself be a link.
fn check_descendants(root: &Path, path: &Path) -> io::Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| invalid_data("outside rip root"))?;
    let mut current = root.to_owned();
    for component in relative.components() {
        current.push(component);
        check_dir(&current)?;
    }
    Ok(())
}

/// Removes any leftover ownership-marked staging directories for `rip_id`
/// (`.ritornel-stage-<rip-id>` or `.ritornel-stage-<normalized>-<hex>`)
/// under `destination_root` when that root is online and the marker confirms
/// ownership for `(rip_id, library_id)`.
pub(crate) fn clean_owned_stage_for_rip(destination_root: &Path, rip_id: &str, library_id: &str) {
    let entries =
        match open_root_subdir(destination_root).and_then(|_| fs::read_dir(destination_root)) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%error, %rip_id, "leaving leftover rip stage in place");
                }
                return;
            }
        };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_stage_dir_name_for_rip(name_str, rip_id) {
            continue;
        }
        let stage_dir = destination_root.join(name_str);
        let res = check_descendants(destination_root, &stage_dir)
            .and_then(|()| remove_owned_stage_dir(&stage_dir, rip_id, library_id));
        if let Err(error) = res
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, %rip_id, "leaving leftover rip stage in place");
        }
    }
}

#[derive(Debug)]
pub(crate) struct StagedGeneration {
    dir: PathBuf,
    generation: u32,
}

impl StagedGeneration {
    /// Consume the writer so it cannot overwrite a committed generation. An open
    /// File works as the source as well as a reader supplied by the extractor.
    pub(crate) fn write(
        self,
        spool: impl Read,
        evidence: &[u8],
        report: &impl Serialize,
        cover: Option<(&[u8], &str)>,
    ) -> io::Result<GenerationFiles> {
        // A retry may already have reused this generation number.
        if fs::read_dir(&self.dir)?.next().is_some() {
            return Err(invalid_data("rip generation already written"));
        }
        self.write_files(spool, evidence, report, cover)
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(&self.dir);
            })
    }

    fn write_files(
        &self,
        spool: impl Read,
        evidence: &[u8],
        report: &impl Serialize,
        cover: Option<(&[u8], &str)>,
    ) -> io::Result<GenerationFiles> {
        let (spool_len, spool_blake3) = atomic_write(&self.dir.join("spool.pcm"), |file| {
            let mut reader = io::BufReader::with_capacity(64 * 1024, spool);
            let mut hash = blake3::Hasher::new();
            loop {
                let buf = reader.fill_buf()?;
                if buf.is_empty() {
                    break;
                }
                file.write_all(buf)?;
                hash.update(buf);
                let n = buf.len();
                reader.consume(n);
            }
            Ok((hash.count(), hash.finalize().to_hex().to_string()))
        })?;
        let report = serde_json::to_vec(report)?;
        atomic_bytes(&self.dir.join("evidence.bin"), evidence)?;
        atomic_bytes(&self.dir.join("report.json"), &report)?;
        if let Some((bytes, _)) = cover {
            atomic_bytes(&self.dir.join("cover.bin"), bytes)?;
        }
        let digest = |bytes: &[u8]| blake3::hash(bytes).to_hex().to_string();
        Ok(GenerationFiles {
            generation: self.generation,
            spool_len,
            spool_blake3,
            evidence_len: evidence.len() as u64,
            evidence_blake3: digest(evidence),
            report_len: report.len() as u64,
            report_blake3: digest(&report),
            cover_len: cover.map(|(bytes, _)| bytes.len() as u64),
            cover_blake3: cover.map(|(bytes, _)| digest(bytes)),
            cover_mime: cover.map(|(_, mime)| mime.to_owned()),
        })
    }
}

impl GenerationFiles {
    fn verify(&self, generations: &Path) -> io::Result<()> {
        check_dir(generations)?;
        let dir = generations.join(format!("{:06}", self.generation));
        verify(&dir.join("spool.pcm"), self.spool_len, &self.spool_blake3)?;
        verify(
            &dir.join("evidence.bin"),
            self.evidence_len,
            &self.evidence_blake3,
        )?;
        verify(
            &dir.join("report.json"),
            self.report_len,
            &self.report_blake3,
        )?;
        let cover = dir.join("cover.bin");
        match (&self.cover_len, &self.cover_blake3, &self.cover_mime) {
            (Some(len), Some(hash), Some(_)) => verify(&cover, *len, hash),
            (None, None, None)
                if matches!(
                    fs::symlink_metadata(&cover), Err(e) if e.kind() == io::ErrorKind::NotFound
                ) =>
            {
                Ok(())
            }
            _ => Err(invalid_data("inconsistent rip cover")),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WorkspaceStore(pub(super) PathBuf);

impl WorkspaceStore {
    fn work(&self) -> io::Result<PathBuf> {
        let work = self.0.join("work");
        check_dir(&work)?;
        Ok(work)
    }

    fn dir(&self, id: &str) -> io::Result<PathBuf> {
        validate_id(id)?;
        Ok(self.work()?.join(id))
    }

    fn result_path(&self, id: &str) -> io::Result<PathBuf> {
        validate_id(id)?;
        let results = self.0.join("results");
        check_dir(&results)?;
        Ok(results.join(format!("{id}.json")))
    }

    pub(crate) fn create(
        &self,
        id: &str,
        plan: FrozenPlan,
        now: &str,
    ) -> io::Result<WorkspaceManifest> {
        super::ensure_store_ready(&self.0)?;
        let dir = self.dir(id)?;
        if self.result_path(id)?.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let manifest = WorkspaceManifest {
            schema_version: SCHEMA_VERSION,
            rip_id: id.to_owned(),
            state: WorkspaceState::Reading,
            created_at: now.to_owned(),
            updated_at: now.to_owned(),
            plan,
            active_generation: None,
            publish: None,
            release_id: None,
            error: None,
        };
        create_dir(&dir)?;
        create_dir(&dir.join("generations"))
            .and_then(|()| self.save(&manifest))
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(&dir);
            })?;
        Ok(manifest)
    }

    fn save(&self, m: &WorkspaceManifest) -> io::Result<()> {
        m.validate(&m.rip_id)?;
        atomic_json(&self.dir(&m.rip_id)?.join("manifest.json"), m)
    }

    pub(crate) fn load(&self, id: &str) -> io::Result<WorkspaceManifest> {
        let m: WorkspaceManifest = read_json(&self.dir(id)?.join("manifest.json"))?;
        m.validate(id)?;
        Ok(m)
    }

    pub(crate) fn list(&self) -> io::Result<Vec<WorkspaceManifest>> {
        let work = match self.work() {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut items = Vec::new();
        for entry in fs::read_dir(work)? {
            let item = entry.and_then(|entry| {
                let path = entry.path();
                self.load(super::name(&path)?)
            });
            match item {
                Ok(m) => items.push(m),
                Err(error) => tracing::warn!(%error, "skipping unreadable rip workspace"),
            }
        }
        items.sort_by(|a, b| a.rip_id.cmp(&b.rip_id));
        Ok(items)
    }

    pub(crate) fn stage_generation(
        &self,
        id: &str,
        generation: u32,
    ) -> io::Result<StagedGeneration> {
        let m = self.load(id)?;
        if !m.state.can_transition(WorkspaceState::Reading)
            || generation <= m.active_generation.as_ref().map_or(0, |g| g.generation)
        {
            return Err(invalid_data("invalid next rip generation"));
        }
        self.sweep(&m)?;
        let dir = self
            .dir(id)?
            .join("generations")
            .join(format!("{generation:06}"));
        create_dir(&dir)?;
        Ok(StagedGeneration { dir, generation })
    }

    pub(crate) fn commit_generation(
        &self,
        id: &str,
        files: GenerationFiles,
        new_state: WorkspaceState,
        now: &str,
    ) -> io::Result<()> {
        use WorkspaceState::*;
        let mut m = self.load(id)?;
        if !matches!(new_state, Held | Reading)
            || !m.state.can_transition(Reading)
            || files.generation <= m.active_generation.as_ref().map_or(0, |g| g.generation)
        {
            return Err(invalid_data("invalid generation commit"));
        }
        m.transition(new_state, now)?;
        files.verify(&self.dir(id)?.join("generations"))?;
        m.active_generation = Some(files);
        self.save(&m)?;
        // A newly committed generation supersedes any prior publish override files.
        let ws_dir = self.dir(id)?;
        if let Err(err) = fs::remove_file(ws_dir.join("published_report.json"))
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%id, %err, "could not remove stale published_report.json");
        }
        self.remove_stale_published_covers(&ws_dir, None);
        if let Err(error) = self.sweep(&m) {
            tracing::warn!(%id, %error, "could not remove old rip generations");
        }
        Ok(())
    }

    pub(crate) fn verify_active_generation(&self, id: &str) -> io::Result<()> {
        self.verify_active(&self.load(id)?)
    }

    /// Reads and verifies only `report.json` of the active generation without
    /// rehashing `spool.pcm`.
    pub(crate) fn load_active_report(&self, id: &str) -> io::Result<Vec<u8>> {
        let m = self.load(id)?;
        let files = m
            .active_generation
            .as_ref()
            .ok_or_else(|| invalid_data("no active generation"))?;
        let generations = self.dir(id)?.join("generations");
        check_dir(&generations)?;
        let path = generations
            .join(format!("{:06}", files.generation))
            .join("report.json");
        verify(&path, files.report_len, &files.report_blake3)?;
        let mut report = Vec::new();
        super::open_file(&path)?.read_to_end(&mut report)?;
        Ok(report)
    }

    /// Reads and verifies only `cover.bin` of the active generation without
    /// rehashing `spool.pcm`.
    pub(crate) fn load_active_cover(&self, id: &str) -> io::Result<Option<(Vec<u8>, String)>> {
        let m = self.load(id)?;
        let files = m
            .active_generation
            .as_ref()
            .ok_or_else(|| invalid_data("no active generation"))?;
        let (Some(len), Some(hash), Some(mime)) =
            (&files.cover_len, &files.cover_blake3, &files.cover_mime)
        else {
            return Ok(None);
        };
        let generations = self.dir(id)?.join("generations");
        check_dir(&generations)?;
        let path = generations
            .join(format!("{:06}", files.generation))
            .join("cover.bin");
        verify(&path, *len, hash)?;
        let mut bytes = Vec::new();
        super::open_file(&path)?.read_to_end(&mut bytes)?;
        Ok(Some((bytes, mime.clone())))
    }

    pub(crate) fn load_active_generation_files(&self, id: &str) -> io::Result<LoadedGeneration> {
        let m = self.load(id)?;
        let files = m
            .active_generation
            .as_ref()
            .ok_or_else(|| invalid_data("no active generation"))?;
        let generations = self.dir(id)?.join("generations");
        files.verify(&generations)?;
        let gen_dir = generations.join(format!("{:06}", files.generation));
        let spool = super::open_file(&gen_dir.join("spool.pcm"))?;
        let mut evidence = Vec::new();
        super::open_file(&gen_dir.join("evidence.bin"))?.read_to_end(&mut evidence)?;
        let mut report = Vec::new();
        super::open_file(&gen_dir.join("report.json"))?.read_to_end(&mut report)?;
        let cover = match &files.cover_mime {
            Some(mime) => {
                let mut bytes = Vec::new();
                super::open_file(&gen_dir.join("cover.bin"))?.read_to_end(&mut bytes)?;
                Some((bytes, mime.clone()))
            }
            None => None,
        };
        Ok(LoadedGeneration {
            spool,
            evidence,
            report,
            cover,
        })
    }

    pub(crate) fn mark_reading(&self, id: &str, now: &str) -> io::Result<WorkspaceManifest> {
        let mut m = self.load(id)?;
        m.transition(WorkspaceState::Reading, now)?;
        m.error = None;
        self.save(&m)?;
        Ok(m)
    }

    pub(crate) fn revert_to_held(
        &self,
        id: &str,
        error: Option<&str>,
        now: &str,
    ) -> io::Result<WorkspaceManifest> {
        let mut m = self.load(id)?;
        self.verify_active(&m)?;
        m.transition(WorkspaceState::Held, now)?;
        m.error = error.map(str::to_owned);
        self.save(&m)?;
        Ok(m)
    }

    pub(crate) fn mark_interrupted(&self, id: &str, now: &str) -> io::Result<WorkspaceManifest> {
        let mut m = self.load(id)?;
        m.transition(WorkspaceState::Interrupted, now)?;
        self.save(&m)?;
        Ok(m)
    }

    pub(crate) fn update_held_metadata(
        &self,
        id: &str,
        selected_edition: Option<String>,
        manual_metadata: Option<Value>,
        now: &str,
    ) -> io::Result<WorkspaceManifest> {
        let mut m = self.load(id)?;
        if m.state != WorkspaceState::Held {
            return Err(invalid_data("workspace is not held"));
        }
        m.plan.selected_edition = selected_edition;
        m.plan.manual_metadata = manual_metadata;
        m.updated_at = now.to_owned();
        self.save(&m)?;
        Ok(m)
    }

    /// Writes content-addressed cover bytes (`published_cover_<hash>.bin`) in
    /// `work/<id>/` without overwriting any previous cover file, returning the
    /// filename to store inside `published_report.json`.
    pub(crate) fn stage_published_cover(&self, id: &str, bytes: &[u8]) -> io::Result<String> {
        let dir = self.dir(id)?;
        check_dir(&dir)?;
        let hash = blake3::hash(bytes).to_hex();
        let file_name = format!("published_cover_{}.bin", &hash[..24]);
        let path = dir.join(&file_name);
        if !path.is_file() {
            atomic_bytes(&path, bytes)?;
        }
        Ok(file_name)
    }

    /// Atomically commits `published_report.json` (the single crash-consistent
    /// commit point referencing `keep_cover_file` + its MIME type), then cleans
    /// up any older unreferenced `published_cover*.bin` files.
    pub(crate) fn commit_published_report(
        &self,
        id: &str,
        report: &impl Serialize,
        keep_cover_file: Option<&str>,
    ) -> io::Result<()> {
        let dir = self.dir(id)?;
        check_dir(&dir)?;
        let report_bytes = serde_json::to_vec(report)?;
        atomic_bytes(&dir.join("published_report.json"), &report_bytes)?;
        self.remove_stale_published_covers(&dir, keep_cover_file);
        Ok(())
    }

    fn remove_stale_published_covers(&self, ws_dir: &Path, keep: Option<&str>) {
        let Ok(entries) = fs::read_dir(ws_dir) else {
            return;
        };
        let mut removed = false;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let is_cover = name_str == "published_cover.bin"
                || (name_str.starts_with("published_cover_") && name_str.ends_with(".bin"));
            if is_cover && keep != Some(name_str) && fs::remove_file(entry.path()).is_ok() {
                removed = true;
            }
        }
        if removed {
            let _ = sync_dir(ws_dir);
        }
    }

    /// Reads `published_report.json` from `work/<id>/` if present.
    pub(crate) fn load_published_report(&self, id: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.dir(id)?.join("published_report.json");
        match super::open_file(&path) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Reads a content-addressed `published_cover_<hash>.bin` referenced by
    /// `published_report.json`.
    pub(crate) fn load_published_cover_file(
        &self,
        id: &str,
        file_name: &str,
    ) -> io::Result<Option<Vec<u8>>> {
        let valid = file_name
            .strip_prefix("published_cover_")
            .and_then(|s| s.strip_suffix(".bin"))
            .is_some_and(|hex| hex.len() == 24 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        if !valid {
            return Err(invalid_data("invalid published cover filename"));
        }
        let path = self.dir(id)?.join(file_name);
        match super::open_file(&path) {
            Ok(mut file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn update_result_summary(
        &self,
        id: &str,
        summary: Value,
    ) -> io::Result<TerminalResult> {
        let mut result = self.load_result(id)?;
        result.summary = Some(summary);
        atomic_json(&self.result_path(id)?, &result)?;
        Ok(result)
    }

    pub(crate) fn save_log(&self, id: &str, text: &str) -> io::Result<String> {
        validate_id(id)?;
        super::ensure_store_ready(&self.0)?;
        let dir = self.0.join("results");
        check_dir(&dir)?;
        let blake3 = blake3::hash(text.as_bytes()).to_hex().to_string();
        super::atomic_bytes(&dir.join(format!("{id}.log")), text.as_bytes())?;
        Ok(blake3)
    }

    pub(crate) fn load_log(&self, id: &str) -> io::Result<Option<String>> {
        validate_id(id)?;
        let path = self.0.join("results").join(format!("{id}.log"));
        match super::open_file(&path) {
            Ok(mut file) => {
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                Ok(Some(text))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn verify_active(&self, m: &WorkspaceManifest) -> io::Result<()> {
        let files = m
            .active_generation
            .as_ref()
            .ok_or_else(|| invalid_data("no active generation"))?;
        files.verify(&self.dir(&m.rip_id)?.join("generations"))
    }

    fn sweep(&self, m: &WorkspaceManifest) -> io::Result<()> {
        let dir = self.dir(&m.rip_id)?.join("generations");
        check_dir(&dir)?;
        let active = m.active_generation.as_ref().map(|g| g.generation);
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(n) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if Some(n) != active
                && name.to_str() == Some(&format!("{n:06}"))
                && entry.file_type()?.is_dir()
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        sync_dir(&dir)
    }

    /// Persist the exact destination before the worker renames the stage.
    pub(crate) fn begin_publish(
        &self,
        id: &str,
        target: PublishTarget,
        now: &str,
    ) -> io::Result<()> {
        let mut m = self.load(id)?;
        m.transition(WorkspaceState::Publishing, now)?;
        m.publish = Some(target);
        self.save(&m)
    }

    pub(crate) fn mark_saved_unimported(
        &self,
        id: &str,
        destination_dir: &Path,
        now: &str,
    ) -> io::Result<()> {
        let mut m = self.load(id)?;
        if m.target()?.destination_dir != destination_dir {
            return Err(invalid_data("unexpected publication destination"));
        }
        m.transition(WorkspaceState::SavedUnimported, now)?;
        self.save(&m)
    }

    pub(crate) fn record_saved_unimported_error(
        &self,
        id: &str,
        error: &str,
        now: &str,
    ) -> io::Result<()> {
        let mut m = self.load(id)?;
        if m.state != WorkspaceState::SavedUnimported {
            return Err(invalid_data("workspace is not saved_unimported"));
        }
        m.error = Some(error.to_owned());
        m.updated_at = now.to_owned();
        self.save(&m)
    }

    /// Narrowly updates only the destination directory of an active
    /// `Publishing` target on rename collision, preserving `stage_dir`,
    /// `expected_artifacts`, and `started_at`.
    pub(crate) fn update_publish_destination(
        &self,
        id: &str,
        new_destination: PathBuf,
        now: &str,
    ) -> io::Result<()> {
        let mut m = self.load(id)?;
        if m.state != WorkspaceState::Publishing {
            return Err(invalid_data("workspace is not publishing"));
        }
        let target = m
            .publish
            .as_mut()
            .ok_or_else(|| invalid_data("missing publication target"))?;
        target.destination_dir = new_destination;
        m.updated_at = now.to_owned();
        self.save(&m)
    }

    pub(crate) fn abort_publish_to_held(&self, id: &str, now: &str) -> io::Result<()> {
        let mut m = self.load(id)?;
        if m.state != WorkspaceState::Publishing {
            return Err(invalid_data("rip is not being published"));
        }
        if m.target()?.destination_matches(&m.plan.destination_root)? {
            return Err(invalid_data("rip is already published"));
        }
        self.verify_active(&m)?;
        self.revert(&mut m, now)
    }

    fn revert(&self, m: &mut WorkspaceManifest, now: &str) -> io::Result<()> {
        m.transition(WorkspaceState::Held, now)?;
        m.target()?.clean_stage(
            &m.plan.destination_root,
            &m.rip_id,
            &m.plan.library_id,
            true,
        );
        m.publish = None;
        self.save(m)
    }

    pub(crate) fn mark_completed(
        &self,
        id: &str,
        release_id: &str,
        destination_dir: &Path,
        summary: Option<Value>,
        now: &str,
    ) -> io::Result<()> {
        if release_id.trim().is_empty() {
            return Err(invalid_data("missing release id"));
        }
        let mut m = self.load(id)?;
        if m.target()?.destination_dir != destination_dir {
            return Err(invalid_data("unexpected publication destination"));
        }
        m.transition(WorkspaceState::Completed, now)?;
        m.release_id = Some(release_id.to_owned());
        self.archive_terminal_result(m, summary)
    }

    pub(crate) fn discard(&self, id: &str, summary: Option<Value>, now: &str) -> io::Result<()> {
        let mut m = self.load(id)?;
        m.transition(WorkspaceState::Discarded, now)?;
        self.archive_terminal_result(m, summary)
    }

    pub(crate) fn mark_failed(&self, id: &str, error: &str, now: &str) -> io::Result<()> {
        let mut m = self.load(id)?;
        m.transition(WorkspaceState::Failed, now)?;
        m.error = Some(error.to_owned());
        if m.active_generation.is_some() {
            self.save(&m)
        } else {
            self.archive_terminal_result(m, None)
        }
    }

    fn archive_terminal_result(
        &self,
        m: WorkspaceManifest,
        summary: Option<Value>,
    ) -> io::Result<()> {
        let result = TerminalResult {
            schema_version: SCHEMA_VERSION,
            rip_id: m.rip_id,
            library_id: m.plan.library_id,
            drive_key: m.plan.drive_key,
            disc_id: m.plan.disc_id,
            state: m.state,
            created_at: m.created_at,
            finished_at: m.updated_at,
            destination_dir: m.publish.map(|target| target.destination_dir),
            release_id: m.release_id,
            error: m.error,
            summary,
        };
        atomic_json(&self.result_path(&result.rip_id)?, &result)?;
        self.remove_work(&result.rip_id)?;
        self.prune()
    }

    pub(crate) fn remove_work_if_present(&self, id: &str) -> io::Result<()> {
        match self.remove_work(id) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn remove_work(&self, id: &str) -> io::Result<()> {
        let dir = self.dir(id)?;
        check_dir(&dir)?;
        // Keep the manifest available to identify the result if spool removal stops.
        if let Err(e) = fs::remove_dir_all(dir.join("generations"))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        fs::remove_dir_all(dir)?;
        sync_dir(&self.work()?)
    }

    pub(crate) fn load_result(&self, id: &str) -> io::Result<TerminalResult> {
        use WorkspaceState::*;
        let result: TerminalResult = read_json(&self.result_path(id)?)?;
        if result.schema_version != SCHEMA_VERSION
            || result.rip_id != id
            || !matches!(result.state, Completed | Discarded | Failed)
        {
            return Err(invalid_data("invalid terminal rip result"));
        }
        Ok(result)
    }

    /// Callers supply fixed-width UTC timestamps so lexical order is chronological.
    pub(crate) fn list_results(&self, limit: usize) -> io::Result<Vec<TerminalResult>> {
        let dir = self.0.join("results");
        match check_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) {
                match self.load_result(id) {
                    Ok(result) => items.push(result),
                    Err(error) => tracing::warn!(%id, %error, "skipping unreadable rip result"),
                }
            }
        }
        items.sort_by(|a, b| {
            b.finished_at
                .cmp(&a.finished_at)
                .then_with(|| b.rip_id.cmp(&a.rip_id))
        });
        items.truncate(limit);
        Ok(items)
    }

    fn prune(&self) -> io::Result<()> {
        let results = self.list_results(usize::MAX)?;
        if results.len() <= MAX_RESULTS {
            return Ok(());
        }
        for item in results.into_iter().skip(MAX_RESULTS) {
            fs::remove_file(self.result_path(&item.rip_id)?)?;
            let log = self.0.join("results").join(format!("{}.log", item.rip_id));
            if let Err(err) = fs::remove_file(log)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
        }
        sync_dir(&self.0.join("results"))
    }

    pub(crate) fn reconcile_on_startup(
        &self,
        current_library_id: &str,
        now: &str,
    ) -> io::Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        let work = match self.work() {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
            Err(e) => return Err(e),
        };
        for entry in fs::read_dir(work)? {
            let path = entry?.path();
            let quarantine = |report: &mut ReconcileReport, reason| -> io::Result<()> {
                report.quarantined.push(super::quarantine(&path, reason)?);
                Ok(())
            };
            let mut m = match super::name(&path).and_then(|id| self.load(id)) {
                Ok(m) => m,
                Err(error) => {
                    tracing::warn!(%error, "quarantining unreadable rip manifest");
                    quarantine(&mut report, "manifest")?;
                    continue;
                }
            };
            if m.plan.library_id != current_library_id {
                quarantine(&mut report, "library")?;
                continue;
            }
            let id = m.rip_id.clone();
            // The result may already be durable even though work/ still exists.
            match self.load_result(&id) {
                Ok(r)
                    if r.library_id == m.plan.library_id
                        && r.disc_id == m.plan.disc_id
                        && r.drive_key == m.plan.drive_key
                        && r.created_at == m.created_at
                        && m.state.can_transition(r.state) =>
                {
                    self.remove_work(&id)?;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => {
                    quarantine(&mut report, "result")?;
                    continue;
                }
            }

            let generations = path.join("generations");
            if check_dir(&generations).is_err()
                || m.active_generation
                    .as_ref()
                    .is_some_and(|g| g.verify(&generations).is_err())
            {
                quarantine(&mut report, "generation")?;
                continue;
            }

            use WorkspaceState::*;
            match m.state {
                Reading if m.active_generation.is_some() => {
                    clean_owned_stage_for_rip(&m.plan.destination_root, &id, &m.plan.library_id);
                    m.transition(Held, now)?;
                    self.save(&m)?;
                    report.reverted_to_held.push(id);
                }
                Reading => {
                    m.transition(Interrupted, now)?;
                    self.save(&m)?;
                    report.interrupted.push(id);
                }
                Interrupted => report.interrupted.push(id),
                Held => {
                    clean_owned_stage_for_rip(&m.plan.destination_root, &id, &m.plan.library_id);
                    report.held.push(id);
                }
                Failed => report.failed.push(id),
                SavedUnimported => report.saved_unimported.push(id),
                Publishing => {
                    let target = m.target()?;
                    let root = &m.plan.destination_root;
                    match target.destination_matches(root) {
                        Ok(true) => {
                            target.clean_stage(root, &id, &m.plan.library_id, false);
                            m.transition(SavedUnimported, now)?;
                            self.save(&m)?;
                            report.promoted_to_saved_unimported.push(id);
                        }
                        Ok(false) if m.active_generation.is_some() => {
                            self.revert(&mut m, now)?;
                            report.reverted_to_held.push(id);
                        }
                        Ok(false) => {
                            quarantine(&mut report, "publication")?;
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(%id, %error, "deferring rip publication verification");
                            report.pending_publish.push(id);
                            continue;
                        }
                    }
                }
                Completed | Discarded => return Err(invalid_data("terminal workspace")),
            }
            // Never sweep before deciding whether to preserve the whole workspace.
            self.sweep(&m)?;
        }
        self.prune()?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::WorkspaceState::*;
    use super::*;
    use crate::discs_store::{DiscsStore, STAGE_MARKER, StageMarker};
    use serde_json::json;

    const ID: &str = "rip_1";
    const LIB: &str = "library";

    fn plan(root: &Path) -> FrozenPlan {
        FrozenPlan {
            library_id: LIB.into(),
            destination_root: root.to_owned(),
            drive_key: "drive-1".into(),
            disc_id: "disc-1".into(),
            selected_edition: None,
            manual_metadata: Some(json!({"title": "Fixture"})),
            rip_mode: "secure".into(),
            output_format: "flac".into(),
            flac_compression: "best".into(),
            gap_mode: "append".into(),
            compute_replaygain: true,
            deemphasize: false,
            write_cue: true,
            write_log: true,
            strict_edges: false,
            eject_after_rip: false,
            naming_template: "auto".into(),
            selected_tracks: Some(vec![1, 3]),
        }
    }

    fn setup() -> (tempfile::TempDir, WorkspaceStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = DiscsStore::new(temp.path()).unwrap();
        assert_eq!(store.root(), temp.path().join("discs"));
        assert!(store.cache_dir().is_dir());
        let work = store.workspaces();
        work.create(ID, plan(temp.path()), "01").unwrap();
        (temp, work)
    }

    fn restart(temp: &tempfile::TempDir) -> ReconcileReport {
        DiscsStore::new(temp.path())
            .unwrap()
            .workspaces()
            .reconcile_on_startup(LIB, "05")
            .unwrap()
    }

    fn generation(store: &WorkspaceStore, n: u32) -> GenerationFiles {
        store
            .stage_generation(ID, n)
            .unwrap()
            .write(
                io::repeat(n as u8).take(131_073),
                b"checkpoint",
                &json!({"generation": n}),
                Some((b"art", "image/jpeg")),
            )
            .unwrap()
    }

    fn held() -> (tempfile::TempDir, WorkspaceStore) {
        let (temp, store) = setup();
        store
            .commit_generation(ID, generation(&store, 1), Held, "02")
            .unwrap();
        (temp, store)
    }

    fn marker() -> StageMarker {
        StageMarker {
            schema_version: 1,
            rip_id: ID.into(),
            library_id: LIB.into(),
            created_at: "03".into(),
        }
    }

    fn target(root: &Path) -> PublishTarget {
        let stage_dir = root.join(".stage");
        fs::create_dir_all(stage_dir.join("tracks")).unwrap();
        marker().write(&stage_dir).unwrap();
        let mut expected_artifacts = Vec::new();
        for rel in ["tracks/one.flac", "album.cue"] {
            let path = stage_dir.join(rel);
            fs::write(&path, rel).unwrap();
            let (size, blake3) = hash_file(&path).unwrap();
            expected_artifacts.push(ArtifactHash {
                rel_path: rel.into(),
                size,
                blake3,
            });
        }
        PublishTarget {
            stage_dir,
            destination_dir: root.join("Album"),
            expected_artifacts,
            started_at: "03".into(),
        }
    }

    fn publishing() -> (tempfile::TempDir, WorkspaceStore, PublishTarget) {
        let (temp, store) = held();
        let target = target(temp.path());
        store.begin_publish(ID, target.clone(), "03").unwrap();
        (temp, store, target)
    }

    fn publish_under(store: &WorkspaceStore, root: &Path) -> PublishTarget {
        store.create(ID, plan(root), "01").unwrap();
        store
            .commit_generation(ID, generation(store, 1), Held, "02")
            .unwrap();
        let target = target(root);
        store.begin_publish(ID, target.clone(), "03").unwrap();
        target
    }

    #[test]
    fn creation_is_exclusive() {
        let (temp, store) = setup();
        let m = store.load(ID).unwrap();
        assert_eq!(m.plan, plan(temp.path()));
        assert_eq!(m.state, Reading);
        assert_eq!(store.list().unwrap(), [m]);
        assert!(store.create(ID, plan(temp.path()), "02").is_err());
        assert!(store.discard(ID, None, "03").is_err());
        assert!(store.stage_generation(ID, 0).is_err());
        assert!(store.verify_active_generation(ID).is_err());
        for id in [
            "",
            ".",
            "..",
            "../a",
            "/a",
            "a:b",
            "a\\b",
            "é",
            &"x".repeat(129),
        ] {
            assert!(store.create(id, plan(temp.path()), "01").is_err(), "{id}");
            assert!(store.load_result(id).is_err());
        }
    }

    #[test]
    fn listing_skips_stray_files_and_invalid_manifests() {
        let (_temp, store) = setup();
        let work = store.work().unwrap();
        fs::write(work.join(".DS_Store"), b"stray").unwrap();
        fs::create_dir(work.join("broken")).unwrap();
        assert_eq!(store.list().unwrap(), [store.load(ID).unwrap()]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_manifest_write_releases_workspace() {
        use std::os::unix::ffi::OsStrExt;
        let (temp, store) = setup();
        let invalid = Path::new(std::ffi::OsStr::from_bytes(b"/\xff"));
        assert!(store.create("new", plan(invalid), "01").is_err());
        assert!(!store.dir("new").unwrap().exists());
        store.create("new", plan(temp.path()), "02").unwrap();
    }

    #[test]
    fn reading_is_interrupted_once() {
        let (temp, store) = setup();
        let stage = store.stage_generation(ID, 1).unwrap();
        fs::write(stage.dir.join("spool.pcm"), b"partial").unwrap();
        assert_eq!(restart(&temp).interrupted, [ID]);
        assert!(!stage.dir.exists());
        assert_eq!(store.load(ID).unwrap().state, Interrupted);
        assert_eq!(
            store.reconcile_on_startup(LIB, "06").unwrap().interrupted,
            [ID]
        );
        assert_eq!(store.load(ID).unwrap().updated_at, "05");
        store.discard(ID, None, "07").unwrap();
        assert_eq!(store.load_result(ID).unwrap().state, Discarded);
        assert!(store.create(ID, plan(temp.path()), "08").is_err());
    }

    #[test]
    fn failed_spool_write_leaves_the_commit_untouched() {
        let (temp, store) = held();
        let old = store.load(ID).unwrap();
        let stage = store.stage_generation(ID, 2).unwrap();
        let path = stage.dir.join("spool.pcm");
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }
        let source = io::repeat(1).take(80_000).chain(Broken);
        assert!(
            stage
                .write(source, b"checkpoint", &json!({}), None)
                .is_err()
        );
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
        assert_eq!(store.load(ID).unwrap(), old);
        store.verify_active_generation(ID).unwrap();
        let retry = generation(&store, 2);
        store
            .commit_generation(ID, retry.clone(), Held, "03")
            .unwrap();
        assert_eq!(store.load(ID).unwrap().active_generation, Some(retry));
        assert_eq!(restart(&temp).held, [ID]);
        store.verify_active_generation(ID).unwrap();
    }

    #[test]
    fn retry_replaces_abandoned_generation() {
        let (_temp, store) = held();
        let abandoned = store.stage_generation(ID, 2).unwrap();
        fs::write(abandoned.dir.join("partial"), b"incomplete").unwrap();
        let retry = generation(&store, 2);
        store.commit_generation(ID, retry, Held, "03").unwrap();
        assert!(!abandoned.dir.join("partial").exists());
        assert!(abandoned.write(io::empty(), b"", &json!({}), None).is_err());
        store.verify_active_generation(ID).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_cover_link_is_not_absence() {
        let (_temp, store) = held();
        let stage = store.stage_generation(ID, 2).unwrap();
        let cover = stage.dir.join("cover.bin");
        let files = stage.write(io::empty(), b"", &json!({}), None).unwrap();
        std::os::unix::fs::symlink("missing", cover).unwrap();
        assert!(store.commit_generation(ID, files, Held, "03").is_err());
        store.verify_active_generation(ID).unwrap();
    }

    #[test]
    fn retry_before_manifest_rename_keeps_first_generation() {
        let (temp, store) = held();
        let old = store.load(ID).unwrap();
        let next = generation(&store, 2);
        let dir = store.dir(ID).unwrap();
        assert!(dir.join("generations/000001").is_dir());
        assert!(dir.join("generations/000002").is_dir());
        let interrupted = atomic_write(&dir.join("manifest.json"), |f| {
            f.write_all(&serde_json::to_vec(&next)?)?;
            Err::<(), _>(io::Error::other("injected failure"))
        });
        assert!(interrupted.is_err());
        assert_eq!(restart(&temp).held, [ID]);
        assert_eq!(store.load(ID).unwrap(), old);
        store.verify_active_generation(ID).unwrap();
        assert!(!dir.join("generations/000002").exists());
    }

    #[test]
    fn retry_after_manifest_rename_keeps_new_generation() {
        let (temp, store) = held();
        let mut m = store.load(ID).unwrap();
        m.active_generation = Some(generation(&store, 2));
        store.save(&m).unwrap();
        let first = store.dir(ID).unwrap().join("generations/000001");
        assert!(first.is_dir());
        assert_eq!(restart(&temp).held, [ID]);
        assert!(!first.exists());
        assert_eq!(store.load(ID).unwrap(), m);
        store.verify_active_generation(ID).unwrap();
    }

    #[test]
    fn commit_verifies_before_replacing_audio() {
        let (_temp, store) = held();
        let mut files = generation(&store, 2);
        let old = store.load(ID).unwrap();
        assert!(store.stage_generation(ID, 1).is_err());
        assert!(
            store
                .commit_generation(ID, files.clone(), Publishing, "03")
                .is_err()
        );
        files.cover_len = None;
        assert!(store.commit_generation(ID, files, Held, "03").is_err());
        assert_eq!(store.load(ID).unwrap(), old);
        store.verify_active_generation(ID).unwrap();
        let source = store.dir(ID).unwrap().join("generations/000001/spool.pcm");
        let files = store
            .stage_generation(ID, 3)
            .unwrap()
            .write(fs::File::open(&source).unwrap(), b"new", &json!({}), None)
            .unwrap();
        assert_eq!(files.spool_len, 131_073);
        assert_eq!(files.spool_blake3, hash_file(&source).unwrap().1);
        store.commit_generation(ID, files, Reading, "04").unwrap();
        store.verify_active_generation(ID).unwrap();
        assert!(!source.exists());
    }

    #[test]
    fn damaged_files_quarantine_all_generations() {
        for file in ["spool.pcm", "evidence.bin", "report.json", "cover.bin"] {
            let (temp, store) = held();
            generation(&store, 2);
            let relative = format!("generations/000001/{file}");
            let path = store.dir(ID).unwrap().join(&relative);
            let mut bytes = fs::read(&path).unwrap();
            bytes[0] ^= 1;
            fs::write(path, &bytes).unwrap();
            assert!(store.verify_active_generation(ID).is_err());
            let report = restart(&temp);
            assert_eq!(report.quarantined.len(), 1);
            assert_eq!(
                fs::read(report.quarantined[0].join(relative)).unwrap(),
                bytes
            );
            assert!(
                report.quarantined[0]
                    .join("generations/000002/spool.pcm")
                    .is_file()
            );
            assert!(store.list().unwrap().is_empty());
        }
    }

    #[test]
    fn foreign_or_unreadable_work_never_overwrites_quarantine() {
        let (temp, store) = held();
        let foreign = store.reconcile_on_startup("another", "03").unwrap();
        assert!(
            foreign.quarantined[0]
                .join("generations/000001/spool.pcm")
                .is_file()
        );
        let mut paths = HashSet::new();
        for kind in ["corrupt", "version", "identity"] {
            let mut m = store.create(ID, plan(temp.path()), "04").unwrap();
            let path = store.dir(ID).unwrap().join("manifest.json");
            match kind {
                "version" => m.schema_version = 2,
                "identity" => m.rip_id = "other".into(),
                _ => {}
            }
            if kind == "corrupt" {
                fs::write(path, "{").unwrap();
            } else {
                atomic_json(&path, &m).unwrap();
            }
            let report = restart(&temp);
            assert!(paths.insert(report.quarantined[0].clone()));
        }
        assert!(paths.iter().all(|p| p.join("manifest.json").exists()));
    }

    #[test]
    fn invalid_targets_leave_manifest_unchanged() {
        let (temp, store) = held();
        let original = target(temp.path());
        let mut t = original.clone();
        for path in [
            "", ".", "..", "/x", "../x", "a/../x", "a/./x", "a//x", "C:/x", "a\\x",
        ] {
            t.expected_artifacts[0].rel_path = path.into();
            assert!(store.begin_publish(ID, t.clone(), "03").is_err(), "{path}");
        }
        t.expected_artifacts.clear();
        assert!(store.begin_publish(ID, t, "03").is_err());
        let mut t = original.clone();
        t.destination_dir = t.stage_dir.clone();
        assert!(store.begin_publish(ID, t, "03").is_err());
        let mut t = original;
        t.stage_dir = temp.path().join("../other");
        assert!(store.begin_publish(ID, t, "03").is_err());
        assert_eq!(store.load(ID).unwrap().state, Held);
    }

    #[test]
    fn crash_before_rename_returns_to_held() {
        let (temp, store, t) = publishing();
        assert_eq!(store.load(ID).unwrap().publish, Some(t.clone()));
        assert_eq!(restart(&temp).reverted_to_held, [ID]);
        assert!(!t.stage_dir.exists());
        assert!(!t.destination_dir.exists());
        assert!(store.load(ID).unwrap().publish.is_none());
        assert_eq!(restart(&temp).held, [ID]);
    }

    #[test]
    fn offline_root_defers_verification_until_it_returns() {
        let temp = tempfile::tempdir().unwrap();
        let store = DiscsStore::new(temp.path()).unwrap().workspaces();
        let root = temp.path().join("rips");
        let offline = temp.path().join("offline");
        let t = publish_under(&store, &root);
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        fs::create_dir(&t.stage_dir).unwrap();
        marker().write(&t.stage_dir).unwrap();
        let extra = store.dir(ID).unwrap().join("generations/000002");
        fs::create_dir(&extra).unwrap();
        let before = store.load(ID).unwrap();
        fs::rename(&root, &offline).unwrap();
        assert_eq!(
            t.destination_matches(&root).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(store.abort_publish_to_held(ID, "04").is_err());
        let pending = restart(&temp);
        assert_eq!(pending.pending_publish, [ID]);
        assert!(pending.quarantined.is_empty());
        assert!(pending.reverted_to_held.is_empty());
        assert_eq!(store.load(ID).unwrap(), before);
        assert!(extra.is_dir());
        assert!(offline.join(".stage").join(STAGE_MARKER).is_file());

        fs::rename(offline, root).unwrap();
        let recovered = restart(&temp);
        assert_eq!(recovered.promoted_to_saved_unimported, [ID]);
        assert!(recovered.pending_publish.is_empty());
        assert_eq!(store.load(ID).unwrap().state, SavedUnimported);
        assert!(!extra.exists());
        assert!(!t.stage_dir.exists());
        assert!(t.destination_dir.join("album.cue").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn linked_root_allows_promotion_and_stage_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let store = DiscsStore::new(temp.path()).unwrap().workspaces();
        let media = temp.path().join("media");
        let root = temp.path().join("rips");
        fs::create_dir(&media).unwrap();
        std::os::unix::fs::symlink(&media, &root).unwrap();
        let t = publish_under(&store, &root);
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        fs::create_dir(&t.stage_dir).unwrap();
        marker().write(&t.stage_dir).unwrap();
        assert!(t.destination_matches(&root).unwrap());
        assert_eq!(restart(&temp).promoted_to_saved_unimported, [ID]);
        assert!(!t.stage_dir.exists());
        assert!(media.join("Album/album.cue").is_file());
    }

    #[test]
    fn crash_after_rename_promotes_exact_album_once() {
        let (temp, store, t) = publishing();
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        assert!(store.abort_publish_to_held(ID, "04").is_err());
        let report = restart(&temp);
        assert_eq!(report.promoted_to_saved_unimported, [ID]);
        assert!(report.reverted_to_held.is_empty());
        assert_eq!(store.load(ID).unwrap().publish, Some(t.clone()));
        assert_eq!(restart(&temp).saved_unimported, [ID]);
        assert!(store.discard(ID, None, "06").is_err());
        assert!(store.abort_publish_to_held(ID, "06").is_err());
        let summary = Some(json!({"tracks": 2}));
        store
            .mark_completed(ID, "release", &t.destination_dir, summary.clone(), "07")
            .unwrap();
        let result = store.load_result(ID).unwrap();
        assert_eq!(result.state, Completed);
        assert_eq!(result.summary, summary);
        assert_eq!(result.release_id.as_deref(), Some("release"));
        assert_eq!(result.destination_dir.as_ref(), Some(&t.destination_dir));
        assert!(store.list().unwrap().is_empty());
        assert!(t.destination_dir.join("tracks/one.flac").is_file());
    }

    #[test]
    fn recovery_cleans_only_the_matching_stage() {
        let (temp, _store, t) = publishing();
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        fs::create_dir(&t.stage_dir).unwrap();
        marker().write(&t.stage_dir).unwrap();
        assert_eq!(restart(&temp).promoted_to_saved_unimported, [ID]);
        assert!(!t.stage_dir.exists());
        assert!(t.destination_dir.join("album.cue").exists());
    }

    #[test]
    fn mismatched_destination_is_untouched() {
        let (temp, store, t) = publishing();
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        let cue = t.destination_dir.join("album.cue");
        fs::write(&cue, "other.cue").unwrap();
        assert_eq!(restart(&temp).reverted_to_held, [ID]);
        assert_eq!(fs::read_to_string(cue).unwrap(), "other.cue");
        store.verify_active_generation(ID).unwrap();
    }

    #[test]
    fn ambiguous_publication_preserves_stage() {
        let (temp, store) = setup();
        let t = target(temp.path());
        store.begin_publish(ID, t.clone(), "03").unwrap();
        assert_eq!(restart(&temp).quarantined.len(), 1);
        assert!(t.stage_dir.join("album.cue").exists());
    }

    #[test]
    fn abort_only_removes_owned_stages() {
        let (_temp, store, t) = publishing();
        let path = t.stage_dir.join(STAGE_MARKER);
        fs::remove_file(&path).unwrap();
        assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
        fs::write(&path, b"{").unwrap();
        assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
        let mut bad = marker();
        bad.schema_version = 2;
        atomic_json(&path, &bad).unwrap();
        assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
        bad.schema_version = 1;
        bad.rip_id = "other".into();
        bad.write(&t.stage_dir).unwrap();
        store.abort_publish_to_held(ID, "04").unwrap();
        assert!(t.stage_dir.join("album.cue").is_file());
        assert_eq!(store.load(ID).unwrap().state, Held);
        remove_owned_stage_dir(&t.stage_dir, "other", LIB).unwrap();
        assert!(!t.stage_dir.exists());
    }

    #[test]
    fn matching_rip_from_another_library_keeps_its_stage() {
        let (temp, _store, t) = publishing();
        let mut foreign = marker();
        foreign.library_id.clear();
        assert!(foreign.write(&t.stage_dir).is_err());
        foreign.library_id = "other".into();
        foreign.write(&t.stage_dir).unwrap();
        assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
        assert_eq!(restart(&temp).reverted_to_held, [ID]);
        assert!(t.stage_dir.join("album.cue").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_prove_ownership_or_publication() {
        use std::os::unix::fs::symlink;
        for item in ["tracks/one.flac", "tracks", ""] {
            let (temp, _store, t) = publishing();
            let other = temp.path().join("other");
            fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
            let path = if item.is_empty() {
                t.destination_dir.clone()
            } else {
                t.destination_dir.join(item)
            };
            fs::rename(&path, &other).unwrap();
            symlink(&other, &path).unwrap();
            symlink(&t.destination_dir, &t.stage_dir).unwrap();
            assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
            assert_eq!(restart(&temp).reverted_to_held, [ID]);
            assert!(t.stage_dir.is_symlink());
            assert!(other.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_marker_does_not_confer_ownership() {
        let (temp, _store, t) = publishing();
        let path = t.stage_dir.join(STAGE_MARKER);
        let other = temp.path().join("marker");
        fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(other, path).unwrap();
        assert!(remove_owned_stage_dir(&t.stage_dir, ID, LIB).is_err());
        assert_eq!(restart(&temp).reverted_to_held, [ID]);
        assert!(t.stage_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_workspace_never_sweeps_another_folder() {
        let (temp, store) = held();
        generation(&store, 2);
        let dir = store.dir(ID).unwrap();
        let other = temp.path().join("other");
        fs::rename(&dir, &other).unwrap();
        std::os::unix::fs::symlink(&other, &dir).unwrap();
        assert_eq!(restart(&temp).quarantined.len(), 1);
        assert!(other.join("generations/000002/spool.pcm").is_file());
    }

    #[test]
    fn failed_audio_is_kept_until_discard() {
        let (temp, store) = held();
        store.mark_failed(ID, "read error", "03").unwrap();
        assert_eq!(restart(&temp).failed, [ID]);
        store.verify_active_generation(ID).unwrap();
        assert!(store.list_results(1).unwrap().is_empty());
        store.discard(ID, None, "06").unwrap();
        let result = store.load_result(ID).unwrap();
        assert_eq!(result.state, Discarded);
        assert_eq!(result.error.as_deref(), Some("read error"));
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn completion_accepts_only_the_recorded_destination() {
        for saved in [true, false] {
            let (temp, store, t) = publishing();
            fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
            assert!(store.mark_saved_unimported(ID, temp.path(), "04").is_err());
            if saved {
                store
                    .mark_saved_unimported(ID, &t.destination_dir, "04")
                    .unwrap();
            }
            assert!(
                store
                    .mark_completed(ID, "r", temp.path(), None, "05")
                    .is_err()
            );
            store
                .mark_completed(ID, "r", &t.destination_dir, None, "05")
                .unwrap();
            assert_eq!(store.load_result(ID).unwrap().state, Completed);
        }
    }

    #[test]
    fn durable_result_wins_over_leftover_work() {
        let (temp, store, t) = publishing();
        fs::rename(&t.stage_dir, &t.destination_dir).unwrap();
        let dir = store.dir(ID).unwrap();
        let saved = temp.path().join("before");
        fs::create_dir(&saved).unwrap();
        fs::copy(dir.join("manifest.json"), saved.join("manifest.json")).unwrap();
        fs::rename(dir.join("generations"), saved.join("generations")).unwrap();
        store
            .mark_completed(ID, "r", &t.destination_dir, None, "04")
            .unwrap();
        fs::rename(saved, &dir).unwrap();
        fs::remove_file(dir.join("generations/000001/spool.pcm")).unwrap();
        let report = restart(&temp);
        assert!(report.promoted_to_saved_unimported.is_empty());
        assert!(report.quarantined.is_empty());
        assert!(!dir.exists());
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.list_results(2).unwrap().len(), 1);
    }

    #[test]
    fn history_retains_newest_results() {
        let (_temp, store) = setup();
        store.mark_failed(ID, "no disc", "000").unwrap();
        let mut result = store.load_result(ID).unwrap();
        assert_eq!(result.state, Failed);
        for n in 1..=MAX_RESULTS {
            result.rip_id = format!("r{n}");
            result.finished_at = format!("{n:03}");
            let path = store.result_path(&result.rip_id).unwrap();
            fs::write(path, serde_json::to_vec(&result).unwrap()).unwrap();
        }
        store.prune().unwrap();
        assert!(!store.result_path(ID).unwrap().exists());
        assert_eq!(store.list_results(usize::MAX).unwrap().len(), MAX_RESULTS);
        assert_eq!(store.list_results(1).unwrap(), [result]);
        assert!(store.list_results(0).unwrap().is_empty());
    }

    #[test]
    fn reconcile_cleans_pre_publish_owned_stage_beside_held_workspace() {
        let (temp, store) = held();
        let stage_dir = temp.path().join(format!(".ritornel-stage-{ID}"));
        fs::create_dir(&stage_dir).unwrap();
        marker().write(&stage_dir).unwrap();
        fs::write(stage_dir.join("01 One.flac"), b"partial").unwrap();

        let report = restart(&temp);
        assert_eq!(report.held, [ID]);
        assert!(
            !stage_dir.exists(),
            "owned leftover stage dir must be removed on startup"
        );
        assert_eq!(store.load(ID).unwrap().state, Held);
    }

    #[test]
    fn crash_during_retry_restores_verified_held_generation() {
        let (temp, store) = held();
        store.mark_reading(ID, "03").unwrap();
        let stage_dir = temp.path().join(format!(".ritornel-stage-{ID}"));
        fs::create_dir(&stage_dir).unwrap();
        marker().write(&stage_dir).unwrap();

        let report = restart(&temp);
        assert_eq!(report.reverted_to_held, [ID]);
        assert!(report.interrupted.is_empty());
        assert!(!stage_dir.exists());
        assert_eq!(store.load(ID).unwrap().state, Held);
        store.verify_active_generation(ID).unwrap();
    }

    #[test]
    fn publishing_forbids_self_transition_and_updates_destination_only() {
        assert!(!Publishing.can_transition(Publishing));
        let (temp, store, t) = publishing();
        let next_dest = temp.path().join("Album (2)");
        store
            .update_publish_destination(ID, next_dest.clone(), "04")
            .unwrap();
        let m = store.load(ID).unwrap();
        let updated = m.publish.unwrap();
        assert_eq!(updated.destination_dir, next_dest);
        assert_eq!(updated.stage_dir, t.stage_dir);
        assert_eq!(updated.expected_artifacts, t.expected_artifacts);
        assert_eq!(updated.started_at, t.started_at);
        // Empty release_id must be rejected by mark_completed.
        assert!(
            store
                .mark_completed(ID, "", &next_dest, None, "05")
                .is_err()
        );
    }

    #[test]
    fn load_active_report_ignores_spool() {
        let (_temp, store) = held();
        // Corrupt spool.pcm: load_active_report must still verify & read report.json
        // without hashing spool.pcm.
        let spool = store.dir(ID).unwrap().join("generations/000001/spool.pcm");
        fs::write(&spool, b"corrupted").unwrap();
        let raw = store.load_active_report(ID).unwrap();
        let val: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(val["generation"], 1);
        assert!(store.verify_active_generation(ID).is_err());
    }

    #[test]
    fn reconcile_cleans_unique_per_attempt_stage_dirs_and_markerless_crash_window() {
        // 1. Unique per-attempt owned stage dir (underscores normalized to hyphens).
        let (temp, store) = held();
        let unique_stage = temp.path().join(".ritornel-stage-rip-1-deadbeef01");
        fs::create_dir(&unique_stage).unwrap();
        marker().write(&unique_stage).unwrap();
        fs::write(unique_stage.join("01 One.flac"), b"partial").unwrap();

        let report = restart(&temp);
        assert_eq!(report.held, [ID]);
        assert!(!unique_stage.exists());

        // 2. Crash after removing `.ritornel-stage.json` before `rename_noreplace`:
        //    reconcile reverts Publishing -> Held and removes verified markerless stage.
        let stage_dir = temp.path().join(".ritornel-stage-rip-1-cafe1234");
        fs::create_dir_all(stage_dir.join("tracks")).unwrap();
        let mut expected_artifacts = Vec::new();
        for rel in ["tracks/one.flac", "album.cue"] {
            let path = stage_dir.join(rel);
            fs::write(&path, rel).unwrap();
            let (size, blake3) = hash_file(&path).unwrap();
            expected_artifacts.push(ArtifactHash {
                rel_path: rel.into(),
                size,
                blake3,
            });
        }
        let pub_target = PublishTarget {
            stage_dir: stage_dir.clone(),
            destination_dir: temp.path().join("Album"),
            expected_artifacts: expected_artifacts.clone(),
            started_at: "03".into(),
        };
        store.begin_publish(ID, pub_target.clone(), "03").unwrap();
        // No `.ritornel-stage.json` exists in `stage_dir` (removed right before crash).
        assert!(!stage_dir.join(STAGE_MARKER).exists());

        let report = restart(&temp);
        assert_eq!(report.reverted_to_held, [ID]);
        assert!(
            !stage_dir.exists(),
            "verified markerless stage dir must be cleaned on Publishing -> Held revert"
        );
        assert_eq!(store.load(ID).unwrap().state, Held);
        assert!(store.load(ID).unwrap().publish.is_none());

        // Subsequent publish succeeds cleanly.
        let stage_dir_2 = temp.path().join(".ritornel-stage-rip-1-cafe5678");
        fs::create_dir_all(stage_dir_2.join("tracks")).unwrap();
        for rel in ["tracks/one.flac", "album.cue"] {
            fs::write(stage_dir_2.join(rel), rel).unwrap();
        }
        let pub_target_2 = PublishTarget {
            stage_dir: stage_dir_2.clone(),
            destination_dir: temp.path().join("Album"),
            expected_artifacts,
            started_at: "06".into(),
        };
        store.begin_publish(ID, pub_target_2, "06").unwrap();
        fs::rename(&stage_dir_2, temp.path().join("Album")).unwrap();
        store
            .mark_saved_unimported(ID, &temp.path().join("Album"), "07")
            .unwrap();
        assert_eq!(store.load(ID).unwrap().state, SavedUnimported);
    }

    #[test]
    fn markerless_stage_with_mismatched_hash_is_preserved() {
        let (temp, store) = held();
        let stage_dir = temp.path().join(".ritornel-stage-rip-1-abcd1234");
        fs::create_dir_all(&stage_dir).unwrap();
        let file = stage_dir.join("album.cue");
        fs::write(&file, b"original").unwrap();
        let (size, blake3) = hash_file(&file).unwrap();
        let pub_target = PublishTarget {
            stage_dir: stage_dir.clone(),
            destination_dir: temp.path().join("Album"),
            expected_artifacts: vec![ArtifactHash {
                rel_path: "album.cue".into(),
                size,
                blake3,
            }],
            started_at: "03".into(),
        };
        store.begin_publish(ID, pub_target, "03").unwrap();
        // Tamper file so hashes do not match.
        fs::write(&file, b"tampered").unwrap();

        let report = restart(&temp);
        assert_eq!(report.reverted_to_held, [ID]);
        assert!(
            stage_dir.exists(),
            "markerless stage dir with hash mismatch must NOT be deleted"
        );
    }

    #[test]
    fn markerless_stage_with_unexpected_extra_file_is_preserved() {
        let (temp, store) = held();
        let stage_dir = temp.path().join(".ritornel-stage-rip-1-dead9999");
        fs::create_dir_all(&stage_dir).unwrap();
        let file = stage_dir.join("album.cue");
        fs::write(&file, b"original").unwrap();
        let (size, blake3) = hash_file(&file).unwrap();
        let extra = stage_dir.join("unrelated.txt");
        fs::write(&extra, b"keep me").unwrap();
        let pub_target = PublishTarget {
            stage_dir: stage_dir.clone(),
            destination_dir: temp.path().join("Album"),
            expected_artifacts: vec![ArtifactHash {
                rel_path: "album.cue".into(),
                size,
                blake3,
            }],
            started_at: "03".into(),
        };
        store.begin_publish(ID, pub_target, "03").unwrap();

        let report = restart(&temp);
        assert_eq!(report.reverted_to_held, [ID]);
        assert!(
            extra.is_file(),
            "markerless stage dir containing an unexpected file must NOT be deleted"
        );
    }
}
