//! Durable CD drive profiles and ripping workspaces. The server holds the data
//! directory lock and serializes mutations for each drive and rip.

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::platform::{
    create_new_private_dir, invalid_data, open_subdir_no_follow, rename_dir, sync_dir,
};

pub(crate) mod profiles;
pub(crate) mod workspace;

pub(crate) const SCHEMA_VERSION: u32 = 1;
pub(crate) const STAGE_MARKER: &str = ".ritornel-stage.json";

#[derive(Clone, Debug)]
pub(crate) struct DiscsStore {
    root: PathBuf,
}

impl DiscsStore {
    pub(crate) fn new(data_dir: &Path) -> io::Result<Self> {
        let store = Self::open_lazy(data_dir);
        store.ensure_ready()?;
        Ok(store)
    }

    pub(crate) fn open_lazy(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("discs"),
        }
    }

    pub(crate) fn exists(&self) -> bool {
        self.root.exists()
    }

    pub(crate) fn ensure_ready(&self) -> io::Result<()> {
        ensure_store_ready(&self.root)
    }

    #[cfg(test)]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub(crate) fn profiles(&self) -> profiles::ProfileStore {
        profiles::ProfileStore(self.root.join("profiles"))
    }

    pub(crate) fn workspaces(&self) -> workspace::WorkspaceStore {
        workspace::WorkspaceStore(self.root.clone())
    }

    /// Advances the persisted monotonic `media_rev` boot epoch by 1 and
    /// returns the starting base for this boot (`0` on first boot,
    /// `1_000_000` on second boot, ...). Guarantees `media_rev` never collides
    /// across server restarts even after a crash during `discs.eject`.
    pub(crate) fn advance_media_rev_epoch(&self) -> io::Result<u64> {
        #[derive(Serialize, Deserialize)]
        struct MediaRevEpoch {
            epoch: u64,
        }
        self.ensure_ready()?;
        let path = self.root.join("media_rev_epoch.json");
        let current = match read_json::<MediaRevEpoch>(&path) {
            Ok(v) => v.epoch,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(_) => 1,
        };
        let next = current.saturating_add(1);
        atomic_json(&path, &MediaRevEpoch { epoch: next })?;
        Ok(current.saturating_mul(1_000_000))
    }
}

pub(super) fn ensure_store_ready(root: &Path) -> io::Result<()> {
    ensure_dir(root)?;
    for name in ["profiles", "work", "results", "quarantine", "cache"] {
        ensure_dir(&root.join(name))?;
    }
    Ok(())
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent().ok_or_else(|| invalid_data("missing parent"))
}

fn name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| invalid_data("invalid file name"))
}

fn check_dir(path: &Path) -> io::Result<()> {
    open_subdir_no_follow(parent(path)?, name(path)?)?;
    Ok(())
}

fn create_dir(path: &Path) -> io::Result<()> {
    create_new_private_dir(path)?;
    sync_dir(parent(path)?).inspect_err(|_| {
        let _ = fs::remove_dir(path);
    })
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_dir(path),
        result => result,
    }
}

fn open_file(path: &Path) -> io::Result<File> {
    let dir = parent(path)?;
    open_subdir_no_follow(parent(dir)?, name(dir)?)?.open_regular(name(path)?)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_reader(io::BufReader::new(open_file(path)?)).map_err(Into::into)
}

fn atomic_write<T>(path: &Path, write: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
    let dir = parent(path)?;
    check_dir(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    let out = write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    sync_dir(dir)?;
    Ok(out)
}

pub(crate) fn atomic_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    atomic_write(path, |file| {
        let mut buf = io::BufWriter::new(file);
        serde_json::to_writer(&mut buf, value)?;
        buf.flush()
    })
}

pub(crate) fn atomic_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write(path, |file| file.write_all(bytes))
}

pub(crate) fn validate_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid_data("invalid disc store identifier"));
    }
    Ok(())
}

// Store slash-separated paths on every system. Path::components alone folds
// away interior dots and repeated separators, and accepts Windows prefixes on Unix.
fn validate_relative(path: &str) -> io::Result<()> {
    if path.contains(['\\', ':', '\0'])
        || path.split('/').any(|s| matches!(s, "" | "." | ".."))
        || !Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(invalid_data("invalid rip artifact path"));
    }
    Ok(())
}

pub(crate) fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut hash = blake3::Hasher::new();
    let size = io::copy(&mut open_file(path)?, &mut hash)?;
    Ok((size, hash.finalize().to_hex().to_string()))
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StageMarker {
    pub(crate) schema_version: u32,
    pub(crate) rip_id: String,
    pub(crate) library_id: String,
    pub(crate) created_at: String,
}

impl StageMarker {
    #[cfg(test)]
    pub(crate) fn write(&self, dir: &Path) -> io::Result<()> {
        validate_id(&self.rip_id)?;
        if self.schema_version != SCHEMA_VERSION || self.library_id.is_empty() {
            return Err(invalid_data("unsupported stage marker"));
        }
        atomic_json(&dir.join(STAGE_MARKER), self)
    }
}

pub(crate) fn remove_owned_stage_dir(
    dir: &Path,
    expected_rip_id: &str,
    expected_library_id: &str,
) -> io::Result<()> {
    validate_id(expected_rip_id)?;
    let opened = open_subdir_no_follow(parent(dir)?, name(dir)?)?;
    let bytes = opened.read_regular_file(STAGE_MARKER, 64 * 1024)?;
    let marker: StageMarker = serde_json::from_slice(&bytes)?;
    if marker.schema_version != SCHEMA_VERSION
        || marker.rip_id != expected_rip_id
        || marker.library_id.is_empty()
        || marker.library_id != expected_library_id
    {
        return Err(invalid_data("rip does not own this staging directory"));
    }
    drop(opened);
    fs::remove_dir_all(dir)?;
    sync_dir(parent(dir)?)
}

fn quarantine(path: &Path, reason: &str) -> io::Result<PathBuf> {
    let source = parent(path)?;
    let dir = parent(source)?.join("quarantine");
    check_dir(&dir)?;
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|s| validate_id(s).is_ok())
        .unwrap_or("unknown");
    let base = dir.join(format!("{id}-{reason}"));
    let mut to = base.clone();
    let mut n = 0_u64;
    loop {
        match fs::symlink_metadata(&to) {
            Ok(_) => {
                n += 1;
                to = base.with_file_name(format!("{id}-{reason}-{n}"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    rename_dir(path, &to)?;
    sync_dir(&dir)?;
    sync_dir(source)?;
    Ok(to)
}
