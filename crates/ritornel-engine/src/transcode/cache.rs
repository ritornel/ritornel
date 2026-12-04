//! Immutable encodes, and the scratch files of tagged copies that are made
//! for one transfer and not kept. Publication, access and eviction share a
//! lock. File I/O runs outside SQLite transactions.

use super::{AudioAsset, Codec, EncoderId, GainTags, Profile, Target};
use crate::{Error, Id, ServerStore};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, atomic::AtomicBool};

#[derive(Debug, Clone, Copy)]
pub enum PinOwner {
    SyncBatch,
    HttpTransfer,
    AbSession,
}

/// One run-scoped consumer can hold several files under the same id.
#[derive(Debug, Clone, Copy)]
pub struct Pin {
    pub id: Id,
    pub owner: PinOwner,
}

#[derive(Debug)]
pub struct Derivative<'a> {
    pub asset: AudioAsset,
    pub encoder: &'a EncoderId,
    pub profile: Profile,
    pub gain_tags: GainTags,
}

impl Derivative<'_> {
    /// What the encode is kept by.
    pub fn key(&self) -> Result<blake3::Hash, Error> {
        Ok(self.object()?.key)
    }

    pub(super) fn object(&self) -> Result<Object, Error> {
        let codec = match self.profile.target {
            Target::Mp3 { .. } => Codec::Mp3,
            Target::Opus { .. } => Codec::Opus,
            Target::Flac {} => Codec::Flac,
        };
        let key = self
            .encoder
            .derivative_key(self.asset, self.profile, self.gain_tags)
            .map_err(Error::Io)?;
        Ok(Object { key, codec })
    }
}

/// What a scratch folder of an encode under way is called by.
const ATTEMPT: &str = "transcode-";

/// What a scratch folder of a tagged copy is called by.
const SCRATCH: &str = "transfer-";

/// The folder the encodes are in.
const ENCODES: &str = "transcodes";

/// The folder tagged copies were once kept in. Its index is gone, and it is
/// removed when the cache opens, until it is.
const RETIRED: &str = "packaged";

#[derive(Debug, Clone, Copy)]
pub(super) struct Object {
    pub(super) key: blake3::Hash,
    pub(super) codec: Codec,
}

impl Object {
    fn path(self, root: &Path) -> PathBuf {
        let key = self.key.to_hex();
        root.join(ENCODES)
            .join(key.as_str().get(..2).unwrap_or_default())
            .join(format!("{key}.{}", self.codec.extension()))
    }
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    object: Object,
    path: PathBuf,
    pub size_bytes: u64,
    pub file_hash: blake3::Hash,
    pub sampled_hash: blake3::Hash,
}
impl CacheEntry {
    pub fn key(&self) -> blake3::Hash {
        self.object.key
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn codec(&self) -> Codec {
        self.object.codec
    }
}

/// Process-local pin leases guarding cached transcode entries from eviction.
/// Pins exist only while the owning process runs, so they live in RAM rather
/// than SQLite.
#[derive(Debug, Default)]
struct PinTable {
    by_entry: HashMap<i64, HashSet<Id>>,
    by_pin: HashMap<Id, HashSet<i64>>,
}

impl PinTable {
    fn hold(&mut self, entry: i64, pin: Pin) {
        self.by_entry.entry(entry).or_default().insert(pin.id);
        self.by_pin.entry(pin.id).or_default().insert(entry);
    }

    fn release(&mut self, pin_id: Id) {
        if let Some(entries) = self.by_pin.remove(&pin_id) {
            for entry in entries {
                if let Some(holders) = self.by_entry.get_mut(&entry) {
                    holders.remove(&pin_id);
                    if holders.is_empty() {
                        self.by_entry.remove(&entry);
                    }
                }
            }
        }
    }

    fn drop_entry(&mut self, entry: i64) {
        if let Some(holders) = self.by_entry.remove(&entry) {
            for pin_id in holders {
                if let Some(entries) = self.by_pin.get_mut(&pin_id) {
                    entries.remove(&entry);
                    if entries.is_empty() {
                        self.by_pin.remove(&pin_id);
                    }
                }
            }
        }
    }

    fn is_pinned(&self, entry: i64) -> bool {
        self.by_entry.contains_key(&entry)
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.by_entry.values().map(HashSet::len).sum()
    }
}

#[derive(Debug)]
pub struct TranscodeCache {
    root: PathBuf,
    budget: u64,
    publication: Mutex<PinTable>,
}

impl TranscodeCache {
    pub const DEFAULT_BUDGET: u64 = 10 * 1024 * 1024 * 1024;

    /// Number of active in-memory pin leases held on cached entries.
    #[cfg(test)]
    pub(crate) fn active_pins(&self) -> usize {
        self.publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .count()
    }

    /// Open once while the server owns the data directory, before workers
    /// start. Reconcile either side of a filesystem/SQLite commit interrupted
    /// by a crash, including a restored index with absent files.
    pub fn open(store: &ServerStore, root: &Path, budget: u64) -> Result<Self, Error> {
        ensure_directory(root)?;
        for name in ["tmp", ENCODES] {
            ensure_directory(&root.join(name))?;
        }
        // What is left of it holds nothing the library cannot make again,
        // and a server that could not remove it all starts without it.
        let retired = root.join(RETIRED);
        if fs::symlink_metadata(&retired).is_ok_and(|found| found.is_dir()) {
            let _ = fs::remove_dir_all(&retired);
        }
        for entry in fs::read_dir(root.join("tmp")).map_err(Error::Io)? {
            let entry = entry.map_err(Error::Io)?;
            if entry.file_type().map_err(Error::Io)?.is_dir()
                && entry.path().extension().is_some_and(|ext| ext == "part")
                && [ATTEMPT, SCRATCH]
                    .iter()
                    .any(|prefix| entry.file_name().to_string_lossy().starts_with(prefix))
            {
                fs::remove_dir_all(entry.path()).map_err(Error::Io)?;
            }
        }
        let cache = Self {
            root: root.into(),
            budget,
            publication: Mutex::new(PinTable::default()),
        };
        let rows = store.read(|db| {
            let mut stmt = db.prepare(
                "SELECT id, cache_key, codec, size_bytes
                 FROM transcode_entry WHERE present = 1",
            )?;
            Ok(stmt
                .query_map([], IndexedFile::read)?
                .collect::<Result<Vec<_>, _>>()?)
        })?;
        let mut kept = HashSet::new();
        let mut unknown = HashSet::new();
        let mut gone = Vec::new();
        for row in rows {
            // Written by a newer server. Its file is swept below by key.
            if codec_named(&row.codec).is_err() {
                unknown.insert(row.key);
                gone.push(row.id);
                continue;
            }
            let path = row.path(root)?;
            if is_present(&path, row.size)? {
                kept.insert(path);
            } else {
                gone.push(row.id);
            }
        }
        // Only descend into the cache-owned tree, never through a link.
        // Sweep before deleting rows so an interrupted startup still knows
        // which unknown-codec keys to remove on retry.
        for bucket in fs::read_dir(root.join(ENCODES)).map_err(Error::Io)? {
            let bucket = bucket.map_err(Error::Io)?;
            if !bucket.file_type().map_err(Error::Io)?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(bucket.path()).map_err(Error::Io)? {
                let entry = entry.map_err(Error::Io)?;
                let path = entry.path();
                if entry.file_type().map_err(Error::Io)?.is_file()
                    && let Some((key, ext)) = object_parts(&path)
                    && (matches!(ext, "mp3" | "opus" | "flac") || unknown.contains(key))
                    && !kept.contains(&path)
                {
                    fs::remove_file(path).map_err(Error::Io)?;
                }
            }
        }
        store.transact(move |tx, _, _| {
            for id in gone {
                tx.execute("DELETE FROM transcode_entry WHERE id=?1", [id])?;
            }
            Ok(())
        })?;
        let pins = cache
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.prune_to(store, &pins, budget)?;
        drop(pins);
        Ok(cache)
    }

    /// The producer writes a new file at the supplied path. On a hit it
    /// is never called. A concurrent winner's bytes take precedence.
    pub fn derivative(
        &self,
        store: &ServerStore,
        spec: Derivative<'_>,
        pin: Pin,
        produce: impl FnOnce(&Path, blake3::Hash) -> io::Result<()>,
    ) -> Result<CacheEntry, Error> {
        let object = spec.object()?;
        self.ensure(store, object, pin, &AtomicBool::new(false), |path| {
            produce(path, object.key)
        })
    }

    pub(super) fn ensure(
        &self,
        store: &ServerStore,
        object: Object,
        pin: Pin,
        cancel: &AtomicBool,
        produce: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<CacheEntry, Error> {
        let path = object.path(&self.root);
        if let Some(hit) = self.lookup(store, object, pin)? {
            return Ok(hit);
        }
        super::check_cancel(cancel).map_err(Error::Io)?;
        // The encoder may make its own scratch files. Keep the entire
        // attempt in a private directory swept as a unit on restart.
        let attempt = tempfile::Builder::new()
            .prefix(ATTEMPT)
            .suffix(".part")
            .tempdir_in(self.root.join("tmp"))
            .map_err(Error::Io)?;
        let part = attempt.path().join("audio.part");
        produce(&part).map_err(Error::Io)?;
        super::check_cancel(cancel).map_err(Error::Io)?;
        let mut file = File::options()
            .read(true)
            .write(true)
            .open(&part)
            .map_err(Error::Io)?;
        file.sync_all().map_err(Error::Io)?;
        let (size_bytes, file_hash, sampled_hash) = hashes(&mut file, cancel).map_err(Error::Io)?;
        drop(file);
        let sql_size =
            i64::try_from(size_bytes).map_err(|_| Error::Invalid("file too large for cache"))?;
        let mut pins = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        super::check_cancel(cancel).map_err(Error::Io)?;
        if let Some(hit) = self.hit(store, &mut pins, object, pin)? {
            return Ok(hit);
        }
        self.prune_to(store, &pins, self.budget.saturating_sub(size_bytes))?;
        super::check_cancel(cancel).map_err(Error::Io)?;
        let parent = path
            .parent()
            .ok_or(Error::Invalid("missing cache parent"))?;
        ensure_directory(parent)?;
        fs::rename(&part, &path).map_err(Error::Io)?;
        let entry_id = store.transact(move |tx, now, _| {
            let key = object.key.to_hex().to_string();
            let id: i64 = tx.query_row(
                "INSERT INTO transcode_entry
                 (cache_key, present, codec, size_bytes, file_hash, sampled_hash,
                  created_at_ms, last_used_at_ms)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT (cache_key) DO UPDATE SET
                   present = 1,
                   codec = excluded.codec,
                   size_bytes = excluded.size_bytes,
                   file_hash = excluded.file_hash,
                   sampled_hash = excluded.sampled_hash,
                   created_at_ms = excluded.created_at_ms,
                   last_used_at_ms = excluded.last_used_at_ms
                 RETURNING id",
                params![
                    key,
                    object.codec.extension(),
                    sql_size,
                    file_hash.as_bytes(),
                    sampled_hash.as_bytes(),
                    now,
                ],
                |row| row.get(0),
            )?;
            Ok(id)
        })?;
        pins.hold(entry_id, pin);
        Ok(CacheEntry {
            object,
            path,
            size_bytes,
            file_hash,
            sampled_hash,
        })
    }

    pub(super) fn lookup(
        &self,
        store: &ServerStore,
        object: Object,
        pin: Pin,
    ) -> Result<Option<CacheEntry>, Error> {
        let mut pins = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.hit(store, &mut pins, object, pin)
    }

    // Caller holds publication across the stat and pin acquisition.
    fn hit(
        &self,
        store: &ServerStore,
        pins: &mut PinTable,
        object: Object,
        pin: Pin,
    ) -> Result<Option<CacheEntry>, Error> {
        let path = object.path(&self.root);
        let found = store.read(|db| {
            Ok(db
                .query_row(
                    "SELECT id, size_bytes, file_hash, sampled_hash
                     FROM transcode_entry WHERE cache_key=?1 AND present = 1",
                    [object.key.to_hex().as_str()],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            size_column(row, 1)?,
                            row.get::<_, [u8; 32]>(2)?,
                            row.get::<_, [u8; 32]>(3)?,
                        ))
                    },
                )
                .optional()?)
        })?;
        let Some((id, size_bytes, full, sample)) = found else {
            return Ok(None);
        };
        if !is_present(&path, size_bytes)? {
            pins.drop_entry(id);
            store.transact(move |tx, _, _| {
                tx.execute("DELETE FROM transcode_entry WHERE id=?1", [id])?;
                Ok(())
            })?;
            return Ok(None);
        }
        store.transact(move |tx, now, _| {
            tx.execute(
                "UPDATE transcode_entry SET last_used_at_ms=?1 WHERE id=?2",
                params![now, id],
            )?;
            Ok(())
        })?;
        pins.hold(id, pin);
        Ok(Some(CacheEntry {
            object,
            path,
            size_bytes,
            file_hash: full.into(),
            sampled_hash: sample.into(),
        }))
    }

    pub fn release(&self, store: &ServerStore, pin_id: Id) -> Result<(), Error> {
        let mut pins = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pins.release(pin_id);
        self.prune_to(store, &pins, self.budget)
    }

    // The publication lock excludes new pins while these rows are removed.
    // Keep a failed unlink indexed so a later eviction can retry it.
    fn prune_to(&self, store: &ServerStore, pins: &PinTable, budget: u64) -> Result<(), Error> {
        let mut evicted = false;
        let outcome = self.evict_until_under_budget(store, pins, budget, &mut evicted);
        if evicted {
            let trim = trim_size_hints(store);
            if outcome.is_ok() {
                trim?;
            }
        }
        outcome
    }

    fn evict_until_under_budget(
        &self,
        store: &ServerStore,
        pins: &PinTable,
        budget: u64,
        evicted: &mut bool,
    ) -> Result<(), Error> {
        let mut unavailable = 0;
        let mut failure = None;
        loop {
            let (needed, victims) = store.read(|db| victims(db, pins, budget, unavailable))?;
            if needed == 0 {
                return Ok(());
            }
            if victims.is_empty() {
                return failure.map_or(Ok(()), Err);
            }
            for row in victims {
                match fs::remove_file(row.path(&self.root)?) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        failure.get_or_insert(Error::Io(e));
                        unavailable += 1;
                        continue;
                    }
                    _ => {}
                }
                store.transact(move |tx, now, _| {
                    // Retain the evicted entry's size hint in place; excess
                    // hints beyond 65,536 are trimmed once after the loop.
                    tx.execute(
                        "UPDATE transcode_entry
                         SET present = 0, codec = NULL, file_hash = NULL,
                             sampled_hash = NULL, created_at_ms = NULL,
                             last_used_at_ms = ?2
                         WHERE id = ?1",
                        params![row.id, now],
                    )?;
                    Ok(())
                })?;
                *evicted = true;
            }
            if failure.is_none() {
                return Ok(());
            }
        }
    }

    /// The length of an encode that was made once, and whether it is in the
    /// cache now.
    pub fn known(
        &self,
        store: &ServerStore,
        key: blake3::Hash,
    ) -> Result<Option<(u64, bool)>, Error> {
        store.read(|db| {
            Ok(db
                .prepare_cached(
                    "SELECT size_bytes, present FROM transcode_entry WHERE cache_key=?1",
                )?
                .query_row([key.to_hex().as_str()], |row| {
                    Ok((size_column(row, 0)?, row.get(1)?))
                })
                .optional()?)
        })
    }

    /// Every encode whose length is known, whether in the cache now (`true`)
    /// or only remembered as a size hint (`false`), read in one snapshot.
    pub fn known_all(
        &self,
        store: &ServerStore,
    ) -> Result<HashMap<blake3::Hash, (u64, bool)>, Error> {
        store.read(|db| {
            let mut found = HashMap::new();
            let mut stmt =
                db.prepare_cached("SELECT cache_key, size_bytes, present FROM transcode_entry")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let hex: String = row.get(0)?;
                if let Ok(key) = blake3::Hash::from_hex(&hex) {
                    found.insert(key, (size_column(row, 1)?, row.get(2)?));
                }
            }
            Ok(found)
        })
    }

    pub fn size_hint(&self, store: &ServerStore, key: blake3::Hash) -> Result<Option<u64>, Error> {
        store.read(|db| {
            Ok(db
                .query_row(
                    "SELECT size_bytes FROM transcode_entry WHERE cache_key=?1",
                    [key.to_hex().as_str()],
                    |row| size_column(row, 0),
                )
                .optional()?)
        })
    }
}

fn ensure_directory(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(Error::Io)?;
    if !fs::symlink_metadata(path).map_err(Error::Io)?.is_dir() {
        return Err(Error::Invalid("cache directory must be a directory"));
    }
    Ok(())
}

fn object_parts(path: &Path) -> Option<(&str, &str)> {
    let key = path.file_stem()?.to_str()?;
    let ext = path.extension()?.to_str()?;
    (blake3::Hash::from_hex(key).is_ok()
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == key.get(..2)
        && !ext.is_empty())
    .then_some((key, ext))
}

fn size_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let size: i64 = row.get(index)?;
    u64::try_from(size).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, size))
}

fn is_present(path: &Path, size: u64) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(file) => Ok(file.is_file() && file.len() == size),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::Io(e)),
    }
}

fn codec_named(name: &str) -> Result<Codec, Error> {
    match name {
        "flac" => Ok(Codec::Flac),
        "mp3" => Ok(Codec::Mp3),
        "opus" => Ok(Codec::Opus),
        _ => Err(Error::Corrupt("bad transcode codec")),
    }
}

struct IndexedFile {
    id: i64,
    key: String,
    codec: String,
    size: u64,
}
impl IndexedFile {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            key: row.get(1)?,
            codec: row.get(2)?,
            size: size_column(row, 3)?,
        })
    }

    fn path(&self, root: &Path) -> Result<PathBuf, Error> {
        let key = blake3::Hash::from_hex(&self.key)
            .map_err(|_| Error::Corrupt("bad transcode cache key"))?;
        let codec = codec_named(&self.codec)?;
        Ok(Object { key, codec }.path(root))
    }
}

fn victims(
    db: &rusqlite::Connection,
    pins: &PinTable,
    budget: u64,
    unavailable: usize,
) -> Result<(u64, Vec<IndexedFile>), Error> {
    let mut total = db.query_row(
        "SELECT coalesce(sum(size_bytes),0) FROM transcode_entry WHERE present = 1",
        [],
        |r| size_column(r, 0),
    )?;
    let needed = total.saturating_sub(budget);
    let mut victims = Vec::new();
    if total > budget {
        let mut oldest = db.prepare(
            "SELECT id, cache_key, codec, size_bytes FROM transcode_entry
             WHERE present = 1
             ORDER BY last_used_at_ms, id",
        )?;
        let mut skipped = 0usize;
        for row in oldest.query_map([], IndexedFile::read)? {
            let row = row?;
            if pins.is_pinned(row.id) {
                continue;
            }
            if skipped < unavailable {
                skipped += 1;
                continue;
            }
            total -= row.size;
            victims.push(row);
            if total <= budget {
                break;
            }
        }
    }
    Ok((needed, victims))
}

/// Hash short files once. Above two MiB the sample is the concatenation of
/// the first and last MiB, with no overlapping bytes.
pub(super) fn hashes(
    file: &mut File,
    cancel: &AtomicBool,
) -> io::Result<(u64, blake3::Hash, blake3::Hash)> {
    const MIB: u64 = 1 << 20;
    let size = file.metadata()?.len();
    if size == 0 {
        return Err(io::Error::other("empty transcode output"));
    }
    let mut full = blake3::Hasher::new();
    super::copy(file, &mut full, cancel, std::convert::identity)?;
    let full = full.finalize();
    let sampled = if size <= 2 * MIB {
        full
    } else {
        let mut h = blake3::Hasher::new();
        file.rewind()?;
        io::copy(&mut file.take(MIB), &mut h)?;
        file.seek(SeekFrom::End(-(MIB as i64)))?;
        io::copy(file, &mut h)?;
        h.finalize()
    };
    Ok((size, full, sampled))
}

impl TranscodeCache {
    /// Occupied bytes and the number of encodes, in one index snapshot.
    pub fn usage(&self, store: &ServerStore) -> Result<(u64, u64), Error> {
        store.read(|db| {
            Ok(db.query_row(
                "SELECT coalesce(sum(size_bytes),0), count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| Ok((size_column(r, 0)?, size_column(r, 1)?)),
            )?)
        })
    }

    pub fn prune_unpinned(&self, store: &ServerStore) -> Result<(), Error> {
        let pins = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.prune_to(store, &pins, 0)
    }

    /// A private folder for one tagged copy, removed when it is dropped and
    /// swept as a unit on restart.
    pub(super) fn scratch(&self) -> io::Result<tempfile::TempDir> {
        tempfile::Builder::new()
            .prefix(SCRATCH)
            .suffix(".part")
            .tempdir_in(self.root.join("tmp"))
    }

    pub(super) fn transfer(
        &self,
        store: &ServerStore,
        key: blake3::Hash,
        pin: Pin,
    ) -> Result<Option<CacheEntry>, Error> {
        let mut pins = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let codec: Option<String> = store.read(|db| {
            Ok(db
                .query_row(
                    "SELECT codec FROM transcode_entry WHERE cache_key=?1 AND present = 1",
                    [key.to_hex().as_str()],
                    |r| r.get(0),
                )
                .optional()?)
        })?;
        let Some(codec) = codec else {
            return Ok(None);
        };
        let codec = codec_named(&codec)?;
        self.hit(store, &mut pins, Object { key, codec }, pin)
    }
}

/// Keeps at most `MAX_SIZE_HINTS` evicted size-hint rows (`present = 0`),
/// removing only the oldest excess rows via the `transcode_entry_hint_lru`
/// partial index.
const MAX_SIZE_HINTS: i64 = 65_536;

fn trim_size_hints(store: &ServerStore) -> Result<(), Error> {
    let count: i64 = store.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM transcode_entry WHERE present = 0",
            [],
            |r| r.get(0),
        )?)
    })?;
    if count <= MAX_SIZE_HINTS {
        return Ok(());
    }
    store.transact(move |tx, _, _| {
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM transcode_entry WHERE present = 0",
            [],
            |r| r.get(0),
        )?;
        let excess = count - MAX_SIZE_HINTS;
        if excess <= 0 {
            return Ok(());
        }
        tx.execute(
            "DELETE FROM transcode_entry
             WHERE id IN (
                 SELECT id FROM transcode_entry
                 WHERE present = 0
                 ORDER BY last_used_at_ms ASC, id ASC
                 LIMIT ?1
             )",
            [excess],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests;
