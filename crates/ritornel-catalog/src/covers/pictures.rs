//! Pictures that were downloaded: `cache/pictures/`, each in a file named by the
//! hash of its bytes, with an index in `server.db` (`picture_cache`). A picture
//! is held when it has both. No backup has either, and everything here can be
//! downloaded again. See "The picture cache" in docs/internals/artwork.md.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use ritornel_contract::{DominantColor, IMAGE_SIZES, Id, hex};
use rusqlite::OptionalExtension;
use tracing::warn;

use super::{CoverError, Covers, NewImage, color_of, decode, pack_color};
use crate::artwork_store::{ContentHash, CoverSubject, OfferId};
use crate::{Catalog, ServerStore};

/// How many bytes of pictures that no release shows are kept, unless
/// [`Covers::with_picture_budget`] says otherwise.
pub const PICTURE_BUDGET: u64 = 512 << 20;

/// Where the pictures are.
#[derive(Debug, Clone)]
pub(super) struct Pictures {
    dir: PathBuf,
    budget: u64,
    /// Held to read a picture or to say that one shows, and alone to add or
    /// remove any. So none goes while it is read, and none is shown that is
    /// being removed. A write of either database may run under it, and nothing in
    /// such a write waits for it.
    gate: Arc<RwLock<()>>,
}

impl Pictures {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            budget: PICTURE_BUDGET,
            gate: Arc::default(),
        }
    }

    fn path(&self, hash: &ContentHash) -> PathBuf {
        self.dir.join(hex::encode(hash))
    }

    fn using(&self) -> Result<RwLockReadGuard<'_, ()>, CoverError> {
        self.gate.read().map_err(|_| poisoned())
    }

    fn changing(&self) -> Result<RwLockWriteGuard<'_, ()>, CoverError> {
        self.gate.write().map_err(|_| poisoned())
    }

    /// The bytes of a picture. `None` when its file is gone or has other bytes,
    /// as one may that a power cut left half-written.
    fn read(&self, hash: &ContentHash) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(hash)) {
            Ok(bytes) => Ok((blake3::hash(&bytes) == *hash).then_some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn poisoned() -> CoverError {
    CoverError::Failed("the picture cache failed before".to_owned())
}

fn unusable(error: impl std::fmt::Display) -> CoverError {
    CoverError::Failed(format!("the picture cache: {error}"))
}

/// A picture that was downloaded, and all that is stored of it.
#[derive(Debug, Clone)]
pub struct FetchedPicture {
    bytes: Vec<u8>,
    facts: NewImage,
    pixels: blake3::Hash,
    color: Option<DominantColor>,
}

impl FetchedPicture {
    /// Reads a downloaded picture. All of it is decoded, so this is for a thread
    /// that may wait.
    pub fn decode(bytes: Vec<u8>) -> Result<Self, CoverError> {
        let unreadable = |error| CoverError::Failed(format!("the picture cannot be read: {error}"));
        let format = image::guess_format(&bytes).map_err(unreadable)?;
        let decoded = decode(&bytes).map_err(unreadable)?;
        let (width, height) = (decoded.width(), decoded.height());
        let color = color_of(&decoded);
        let mut pixels = blake3::Hasher::new();
        pixels.update(&width.to_le_bytes());
        pixels.update(&height.to_le_bytes());
        pixels.update(&decoded.into_rgba8());
        Ok(Self {
            facts: NewImage {
                hash: blake3::hash(&bytes).into(),
                mime: format.to_mime_type().to_owned(),
                width: Some(width),
                height: Some(height),
                bytes: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                color: color.map(pack_color),
            },
            pixels: pixels.finalize(),
            color,
            bytes,
        })
    }

    pub(crate) fn facts(&self) -> &NewImage {
        &self.facts
    }

    /// The hash of its bytes, which it is kept by.
    pub fn content_hash(&self) -> ContentHash {
        self.facts.hash
    }
}

impl Covers {
    /// Keeps up to this many bytes of pictures that no release shows.
    #[must_use]
    pub fn with_picture_budget(mut self, bytes: u64) -> Self {
        self.pictures.budget = bytes;
        self
    }

    /// Keeps the picture of an offer, and gives its ID. Room is made by letting go
    /// of the pictures that were used longest ago. One that shows never goes, and
    /// neither does one of `wanted`, by its hash. `None` when the offer is not
    /// waiting for a picture any more, or the `album` is anything else by now than
    /// when it was asked for.
    pub fn store_fetched_picture(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        album: &CoverSubject,
        offer: OfferId,
        picture: &FetchedPicture,
        wanted: &HashSet<ContentHash>,
    ) -> Result<Option<Id>, CoverError> {
        let _changing = self.pictures.changing()?;
        let hash = picture.content_hash();
        self.store_file(&self.pictures.path(&hash), &picture.bytes)?;
        let facts = picture.facts().clone();
        let pixels: ContentHash = picture.pixels.into();
        servers.transact(move |tx, now, _| {
            tx.execute(
                "INSERT INTO picture_cache
                   (content_hash, pixel_hash, mime_type, width, height, size_bytes,
                    created_at_ms, last_used_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                 ON CONFLICT (content_hash) DO UPDATE SET
                   last_used_at_ms = excluded.last_used_at_ms",
                (
                    facts.hash,
                    pixels,
                    facts.mime,
                    facts.width,
                    facts.height,
                    facts.bytes,
                    now,
                ),
            )?;
            Ok(())
        })?;
        // The library names a picture only once it is held.
        let art = library.store_offered_picture(album.clone(), offer, picture)?;
        if let Some(art) = art {
            // A grey picture has no colour to store in the library.
            self.store_color(art, picture.color);
        }
        let keeps = |of: &ContentHash| (art.is_some() && *of == hash) || wanted.contains(of);
        if let Err(error) = self.evict(library, servers, keeps) {
            warn!(%error, "no room was made in the picture cache");
        }
        Ok(art)
    }

    /// Has the picture of a stored offer show for its release, where that has none
    /// of its own. Says whether it does. When the cache has lost it, or a part of
    /// it, it does not, and the offer waits for a download again.
    pub fn show_fetched_cover(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        offer: OfferId,
    ) -> Result<bool, CoverError> {
        let Some(hash) = library.offered_picture(&offer)? else {
            return Ok(false);
        };
        {
            let _using = self.pictures.using()?;
            if self.holds(servers, &hash)? {
                return Ok(library.show_offer(offer)?);
            }
        }
        let _changing = self.pictures.changing()?;
        if !self.holds(servers, &hash)? {
            self.let_go(library, servers, vec![hash])?;
        }
        Ok(false)
    }

    /// Whether a picture has a row, and a file as long as that says.
    fn holds(&self, servers: &ServerStore, hash: &ContentHash) -> Result<bool, CoverError> {
        let size: Option<i64> = servers.read(|connection| {
            Ok(connection
                .prepare_cached("SELECT size_bytes FROM picture_cache WHERE content_hash = ?1")?
                .query_row([hash], |row| row.get("size_bytes"))
                .optional()?)
        })?;
        let file = std::fs::metadata(self.pictures.path(hash)).ok();
        let held = file.filter(|file| file.is_file()).map(|file| file.len());
        Ok(held.is_some() && held == size.map(i64::unsigned_abs))
    }

    /// Checks every downloaded picture that the library names against the cache,
    /// before the hub serves any. One whose bytes are gone, as after a restore,
    /// shows no longer and can be downloaded again. The library is written once
    /// for all of them, and not at all when none is gone.
    pub fn reconcile_displayed_artwork(
        &self,
        library: &Catalog,
        servers: &ServerStore,
    ) -> Result<(), CoverError> {
        let _changing = self.pictures.changing()?;
        let indexed: HashMap<ContentHash, u64> = servers.read(|connection| {
            let mut all =
                connection.prepare("SELECT content_hash, size_bytes FROM picture_cache")?;
            let rows = all.query_map([], |row| {
                Ok((
                    row.get("content_hash")?,
                    row.get::<_, i64>("size_bytes")?.unsigned_abs(),
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })?;
        let mut held = HashSet::new();
        for entry in std::fs::read_dir(&self.pictures.dir).map_err(unusable)? {
            let entry = entry.map_err(unusable)?;
            let name = entry.file_name();
            let hash: Option<ContentHash> = name.to_str().and_then(hex::decode_array);
            let file = entry.metadata().map_err(unusable)?;
            match hash {
                Some(hash) if file.is_file() && indexed.get(&hash) == Some(&file.len()) => {
                    held.insert(hash);
                }
                // Nothing would ever remove it later, as no row counts it. What
                // cannot be removed is in nobody's way.
                _ => drop(std::fs::remove_file(entry.path())),
            }
        }
        let mut lost = library.fetched_pictures(true)?;
        lost.extend(indexed.into_keys());
        lost.retain(|hash| !held.contains(hash));
        self.let_go(library, servers, lost.into_iter().collect())
    }

    /// The bytes of the picture `art`, if it was downloaded and is held. When the
    /// library names it and it is not, it is named no longer.
    pub(super) fn fetched(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        art: Id,
    ) -> Result<Option<Vec<u8>>, CoverError> {
        let Some(hash) = library.fetched_picture(art)? else {
            return Ok(None);
        };
        let read = {
            let _using = self.pictures.using()?;
            self.pictures.read(&hash).map_err(unusable)?
        };
        let noted = if read.is_some() {
            self.note_used(servers, hash)
        } else {
            self.lose(library, servers, hash)
        };
        if let Err(error) = noted {
            warn!(%art, %error, "the picture cache could not be brought up to date");
        }
        Ok(read)
    }

    fn note_used(&self, servers: &ServerStore, hash: ContentHash) -> Result<(), CoverError> {
        servers.transact(move |tx, now, _| {
            tx.execute(
                "UPDATE picture_cache SET last_used_at_ms = ?2 WHERE content_hash = ?1",
                (hash, now),
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// Lets go of a picture that could not be read, unless it is held again by
    /// now.
    fn lose(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        hash: ContentHash,
    ) -> Result<(), CoverError> {
        let _changing = self.pictures.changing()?;
        if self.pictures.read(&hash).map_err(unusable)?.is_some() {
            return Ok(());
        }
        self.let_go(library, servers, vec![hash])
    }

    /// Removes the pictures that the budget has no room for, of those that nothing
    /// shows or `keeps`. The ones used last are given room first, and one that does
    /// not fit takes none from those before it.
    fn evict(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        keeps: impl Fn(&ContentHash) -> bool,
    ) -> Result<(), CoverError> {
        let shown = library.fetched_pictures(false)?;
        let budget = self.pictures.budget;
        let evicted = servers.read(|connection| {
            let mut newest_first = connection.prepare_cached(
                "SELECT content_hash, size_bytes FROM picture_cache
                 ORDER BY last_used_at_ms DESC, content_hash DESC",
            )?;
            let mut rows = newest_first.query([])?;
            let (mut kept, mut evicted) = (0_u64, Vec::new());
            while let Some(row) = rows.next()? {
                let hash: ContentHash = row.get("content_hash")?;
                if shown.contains(&hash) || keeps(&hash) {
                    continue;
                }
                let with = kept.saturating_add(row.get::<_, i64>("size_bytes")?.unsigned_abs());
                if with <= budget {
                    kept = with;
                } else {
                    evicted.push(hash);
                }
            }
            Ok(evicted)
        })?;
        self.let_go(library, servers, evicted)
    }

    /// Removes pictures, with [`Pictures::changing`] held: first from the library,
    /// so that it never names one that is gone, then their files, their rows and
    /// the scaled copies made of them. The copies stay where a file of the library
    /// has the same picture. A file that cannot be removed keeps its row, and is
    /// tried again later.
    fn let_go(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        mut pictures: Vec<ContentHash>,
    ) -> Result<(), CoverError> {
        if pictures.is_empty() {
            return Ok(());
        }
        let arts = library.picture_ids(Some(&pictures))?;
        library.forget_pictures(pictures.clone())?;
        // The library may have dropped one's ID earlier, with its last offer. Its
        // copies are then those that nothing in the library has.
        if arts.len() == pictures.len() {
            let left = library.picture_ids(Some(&pictures))?;
            for art in arts.difference(&left) {
                for size in IMAGE_SIZES {
                    let _ = std::fs::remove_file(self.path(*art, *size));
                }
                let _ = std::fs::remove_file(self.color_path(*art));
            }
        } else {
            self.sweep_copies(&library.picture_ids(None)?)?;
        }
        pictures.retain(
            |hash| match std::fs::remove_file(self.pictures.path(hash)) {
                Ok(()) => true,
                Err(error) => error.kind() == io::ErrorKind::NotFound,
            },
        );
        servers.transact(move |tx, _, _| {
            let mut gone =
                tx.prepare_cached("DELETE FROM picture_cache WHERE content_hash = ?1")?;
            for hash in &pictures {
                gone.execute([hash])?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Removes the scaled copies and colours of every picture that is not in
    /// `known`.
    fn sweep_copies(&self, known: &HashSet<Id>) -> Result<(), CoverError> {
        for entry in std::fs::read_dir(&self.covers).map_err(unusable)? {
            let entry = entry.map_err(unusable)?;
            let name = entry.file_name();
            // `{id}-{size}.jpg` or `{id}.color`.
            let id = name.to_str().and_then(|name| name.get(..36));
            let id = id.and_then(|id| id.parse::<Id>().ok());
            if id.is_some_and(|id| !known.contains(&id)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}
