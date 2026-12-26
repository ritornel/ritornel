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
    pub(crate) gap_mode: String,
    pub(crate) deemphasize: bool,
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
        for file in &self.expected_artifacts {
            let path = self.destination_dir.join(&file.rel_path);
            check_descendants(&self.destination_dir, super::parent(&path)?)?;
            verify(&path, file.size, &file.blake3)?;
        }
        Ok(())
    }

    // After a rename the stage name may be absent, reused, or even another
    // spelling of the saved directory on a case-insensitive volume.
    fn clean_stage(&self, root: &Path, id: &str, expected_library_id: &str) {
        let cleanup = || -> io::Result<()> {
            open_root_subdir(root)?;
            check_descendants(root, &self.stage_dir)?;
            match same_folder(&self.stage_dir, &self.destination_dir) {
                Ok(true) => return Err(invalid_data("stage aliases saved album")),
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            remove_owned_stage_dir(&self.stage_dir, id, expected_library_id)
        };
        if let Err(error) = cleanup()
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, %id, "leaving rip stage in place");
        }
    }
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
        let mut items = Vec::new();
        for entry in fs::read_dir(self.work()?)? {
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
        if let Err(error) = self.sweep(&m) {
            tracing::warn!(%id, %error, "could not remove old rip generations");
        }
        Ok(())
    }

    pub(crate) fn verify_active_generation(&self, id: &str) -> io::Result<()> {
        self.verify_active(&self.load(id)?)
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
        m.target()?
            .clean_stage(&m.plan.destination_root, &m.rip_id, &m.plan.library_id);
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
        check_dir(&dir)?;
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
        }
        sync_dir(&self.0.join("results"))
    }

    pub(crate) fn reconcile_on_startup(
        &self,
        current_library_id: &str,
        now: &str,
    ) -> io::Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        for entry in fs::read_dir(self.work()?)? {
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
                Reading => {
                    m.transition(Interrupted, now)?;
                    self.save(&m)?;
                    report.interrupted.push(id);
                }
                Interrupted => report.interrupted.push(id),
                Held => report.held.push(id),
                Failed => report.failed.push(id),
                SavedUnimported => report.saved_unimported.push(id),
                Publishing => {
                    let target = m.target()?;
                    let root = &m.plan.destination_root;
                    match target.destination_matches(root) {
                        Ok(true) => {
                            target.clean_stage(root, &id, &m.plan.library_id);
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
            gap_mode: "append".into(),
            deemphasize: false,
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
}
