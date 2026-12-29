//! Pictures that were downloaded: `cache/pictures/`, each in a file named by the
//! hash of its bytes, with an index in `server.db` (`picture_cache`). A picture
//! is held when it has both. No backup has either, and everything here can be
//! downloaded again. See "The picture cache" in docs/internals/artwork.md.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{DynamicImage, ImageEncoder as _, ImageFormat};
use ritornel_contract::{DominantColor, IMAGE_SIZES, Id, hex};
use rusqlite::OptionalExtension;
use tracing::warn;

use super::{CoverError, Covers, NewImage, color_of, decode, pack_color};
use crate::artwork_decisions::MissingPick;
use crate::artwork_store::{ContentHash, OfferId, PICKED, SubjectState};
use crate::{Catalog, Error, ServerStore};

/// How many bytes of pictures that nothing shows are kept, unless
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

/// The quality of a crop's JPEG. It is scaled and encoded again for clients.
const CROP_QUALITY: u8 = 92;

/// EXIF that says what software made a file, and nothing else.
fn software(name: &str) -> Vec<u8> {
    let text = [name.as_bytes(), &[0]].concat();
    let count = u32::try_from(text.len()).unwrap_or(u32::MAX);
    // One entry, whose text starts after it and after the end of the list.
    let mut exif = b"II*\0\x08\0\0\0\x01\0\x31\x01\x02\0".to_vec();
    exif.extend(count.to_le_bytes());
    exif.extend(26_u32.to_le_bytes());
    exif.extend(0_u32.to_le_bytes());
    exif.extend(text);
    exif
}

/// A picture that was downloaded, and all that is stored of it.
#[derive(Debug, Clone)]
pub struct FetchedPicture {
    bytes: Vec<u8>,
    facts: NewImage,
    pixels: blake3::Hash,
    color: Option<DominantColor>,
    /// How wide and high the picture is that it was cut from, if it was.
    cut_from: Option<(u32, u32)>,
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
            cut_from: None,
        })
    }

    /// A picture that was cut from another of this `size`: a PNG of what came as one,
    /// and a JPEG of all else. `made_by` goes into the file, so what another version of
    /// that cuts is another picture.
    pub fn cut_out(
        original: &[u8],
        cut: &DynamicImage,
        size: (u32, u32),
        made_by: &str,
    ) -> Result<Self, CoverError> {
        let unwritable = |error| CoverError::Failed(format!("a crop cannot be written: {error}"));
        let mut bytes = Vec::new();
        if image::guess_format(original).ok() == Some(ImageFormat::Png) {
            let mut png = PngEncoder::new(&mut bytes);
            // Only a format that has no EXIF refuses it.
            let _ = png.set_exif_metadata(software(made_by));
            cut.write_with_encoder(png).map_err(unwritable)?;
        } else {
            let mut jpeg = JpegEncoder::new_with_quality(&mut bytes, CROP_QUALITY);
            let _ = jpeg.set_exif_metadata(software(made_by));
            let cut = cut.to_rgb8();
            cut.write_with_encoder(jpeg).map_err(unwritable)?;
        }
        let mut picture = Self::decode(bytes)?;
        picture.cut_from = Some(size);
        Ok(picture)
    }

    pub(crate) fn cut_from(&self) -> Option<(u32, u32)> {
        self.cut_from
    }

    pub(crate) fn facts(&self) -> &NewImage {
        &self.facts
    }

    /// The file.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The hash of its bytes, which it is kept by.
    pub fn content_hash(&self) -> ContentHash {
        self.facts.hash
    }
}

impl Covers {
    /// Keeps up to this many bytes of pictures that nothing shows.
    #[must_use]
    pub fn with_picture_budget(mut self, bytes: u64) -> Self {
        self.pictures.budget = bytes;
        self
    }

    /// Keeps the picture of an offer, and gives its ID. Room is made by letting go
    /// of the pictures that were used longest ago. One that shows or that a listener
    /// picked never goes. `None` when the offer is not waiting for a picture any more,
    /// or its subject is anything else by now than when it was asked for.
    pub fn store_fetched_picture(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        state: &SubjectState,
        offer: OfferId,
        picture: &FetchedPicture,
    ) -> Result<Option<Id>, CoverError> {
        self.store_picture(library, servers, picture, || {
            library.store_offered_picture(state.clone(), offer, picture)
        })
    }

    /// The same for a picture that a listener picked, which shows from then on. `None`
    /// when it is not what is chosen any more. One that `is_only_picked` is not to show
    /// without the choice, so the offers of it that wait are dropped.
    pub fn store_picked_picture(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        pick: &MissingPick,
        picture: &FetchedPicture,
        is_only_picked: bool,
    ) -> Result<Option<Id>, CoverError> {
        self.store_picture(library, servers, picture, || {
            library.store_picked_picture(pick, picture, is_only_picked)
        })
    }

    /// Has the picks that stand keep their pictures where the cache has them all the
    /// same, and those in force show: one that was put back once nothing else in the
    /// library had its picture. One that waits has it for when it is in force.
    pub fn show_held_picks(
        &self,
        library: &Catalog,
        servers: &ServerStore,
    ) -> Result<(), CoverError> {
        let _using = self.pictures.using()?;
        self.project_picks(library, servers)
    }

    /// The same, with [`Pictures::using`] or [`Pictures::changing`] held.
    fn project_picks(&self, library: &Catalog, servers: &ServerStore) -> Result<(), CoverError> {
        let mut found = HashMap::new();
        for (choice, hash) in library.unheld_picks()? {
            if !self.holds(servers, &hash)? {
                continue;
            }
            let facts = servers.read(|connection| {
                let facts = connection.query_row(
                    "SELECT mime_type, width, height, size_bytes FROM picture_cache
                     WHERE content_hash = ?1",
                    [hash],
                    |row| {
                        Ok(NewImage {
                            hash,
                            mime: row.get("mime_type")?,
                            width: row.get("width")?,
                            height: row.get("height")?,
                            bytes: row.get("size_bytes")?,
                            color: None,
                        })
                    },
                )?;
                Ok(facts)
            })?;
            found.insert(choice, facts);
        }
        Ok(library.project_held_picks(found)?)
    }

    /// Keeps a picture, which the library is told of by `name`.
    fn store_picture(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        picture: &FetchedPicture,
        name: impl FnOnce() -> Result<Option<Id>, Error>,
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
        let art = name()?;
        if let Some(art) = art {
            // A grey picture has no colour to store in the library.
            self.store_color(art, picture.color);
        }
        let keeps = |of: &ContentHash| art.is_some() && *of == hash;
        if let Err(error) = self.evict(library, servers, keeps) {
            warn!(%error, "no room was made in the picture cache");
        }
        Ok(art)
    }

    /// Has the picture of a stored offer show for its subject, unless a listener said what
    /// does. Says whether it does. A cover that is misshapen, or as small as the one that
    /// the album's files have, does not. When the cache has lost it, or a part of it, it
    /// does not either, and the offer waits for a download again.
    pub fn show_fetched_picture(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        offer: OfferId,
    ) -> Result<bool, CoverError> {
        let Some(hash) = library.offered_picture(&offer)? else {
            return Ok(false);
        };
        let shown = self.while_held(library, servers, &[hash], || library.show_offer(offer))?;
        Ok(shown.unwrap_or(false))
    }

    /// Runs `work`, a write that may have these pictures show, while none of them can
    /// be removed. `None`, and nothing is run, when the cache has lost one, which the
    /// library does not name from then on.
    pub fn while_held<T>(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        pictures: &[ContentHash],
        work: impl FnOnce() -> Result<T, Error>,
    ) -> Result<Option<T>, CoverError> {
        let lost = || -> Result<Vec<ContentHash>, CoverError> {
            let mut lost = Vec::new();
            for hash in pictures {
                if !self.holds(servers, hash)? {
                    lost.push(*hash);
                }
            }
            Ok(lost)
        };
        {
            let _using = self.pictures.using()?;
            if lost()?.is_empty() {
                return Ok(Some(work()?));
            }
        }
        let _changing = self.pictures.changing()?;
        self.let_go(library, servers, lost()?)?;
        Ok(None)
    }

    /// The hashes of the size and the pixels of these pictures, of those that the
    /// cache has. The same picture has the same from every source.
    pub fn pixel_hashes(
        &self,
        servers: &ServerStore,
        pictures: impl IntoIterator<Item = ContentHash>,
    ) -> Result<HashMap<ContentHash, ContentHash>, CoverError> {
        let hashes = servers.read(|connection| {
            let mut one = connection
                .prepare_cached("SELECT pixel_hash FROM picture_cache WHERE content_hash = ?1")?;
            let mut hashes = HashMap::new();
            for hash in pictures {
                let pixels = one.query_row([hash], |row| row.get("pixel_hash"));
                hashes.extend(pixels.optional()?.map(|pixels| (hash, pixels)));
            }
            Ok(hashes)
        })?;
        Ok(hashes)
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
    /// shows no longer and can be downloaded again, and nothing takes the place of one
    /// that a listener picked. The library is written once for all of them. A pick whose
    /// picture is there and that the library names none for has it again, in another
    /// write. Between the two, a cover goes that only a suggested match found, where this
    /// run does not look for covers by those. After a restore none is left by then, so that
    /// takes no write of its own. Nothing is written where all is as it should be.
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
        self.let_go(library, servers, lost.into_iter().collect())?;
        library.settle_suggested_covers()?;
        self.project_picks(library, servers)
    }

    /// Find old crops without changing any offers or displays. Each image has a
    /// unique content hash. Read its header once, outside the database snapshot.
    pub fn old_crops(&self, library: &Catalog, version: u32) -> Result<HashSet<Id>, CoverError> {
        let _using = self.pictures.using()?;
        let images = library.read(|db| {
            let mut query = db.prepare(
                "SELECT public_uuid, content_hash FROM image WHERE id IN (
                   SELECT image_id FROM artwork_offer WHERE subject_kind <> 'album_cover'
                     AND key_kind <> ?1 AND address IS NOT NULL AND image_id IS NOT NULL)",
            )?;
            let rows = query.query_map([PICKED], |row| {
                Ok((
                    Id::from_bytes(row.get("public_uuid")?),
                    row.get("content_hash")?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        // Both encoders write our single EXIF entry before the pixels.
        let previous: Vec<_> = (1..version)
            .map(|rule| software(&format!("ritornel-crop {rule}")))
            .collect();
        let mut old = HashSet::new();
        for (id, hash) in images {
            let Ok(file) = std::fs::File::open(self.pictures.path(&hash)) else {
                continue;
            };
            let mut header = Vec::new();
            if file.take(4096).read_to_end(&mut header).is_ok()
                && previous
                    .iter()
                    .any(|tag| header.windows(tag.len()).any(|part| part == tag))
            {
                old.insert(id);
            }
        }
        Ok(old)
    }

    /// A replacement is on disk before it can show. A missing replacement
    /// means the original failed the face check, never a failed download.
    pub fn replace_crop(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        state: SubjectState,
        offer: OfferId,
        old: Id,
        replacement: Option<&FetchedPicture>,
    ) -> Result<Option<Id>, CoverError> {
        let settle = || library.replace_crop(state, offer, old, replacement);
        match replacement {
            Some(picture) => self.store_picture(library, servers, picture, settle),
            None => Ok(settle()?),
        }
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
