//! Covers: a picture's bytes read from where they are, scaled to a served
//! size, and kept in the cache. See "Media" in
//! docs/internals/contract.md, and "Data directory" in docs/internals/server.md.
//!
//! `library.db` keeps a picture as the hash of its bytes, and where it came
//! with: embedded in a file, a folder image beside one, or a file of a
//! picture folder (an artist's portrait). The bytes stay there, and are
//! read with the scan's own reader. [`Covers::render`] finds a source that still has
//! them, decodes them, scales them to fit the size asked for, writes the
//! result as a JPEG in `cache/tmp/` and renames it into
//! `cache/covers/`, where [`Covers::cached`] finds it next time. A cover
//! whose files are all gone is gone too.
//!
//! A picture that was downloaded for an album without art of its own is kept
//! in `cache/pictures/`, which [`Covers::render`] reads when no file has it. A
//! device is only ever sent a picture of the library's own files
//! ([`Catalog::original_cover`]).
//!
//! Every step here waits on a disk or works the processor, so none of it
//! runs on an async worker. The server runs it on threads of its own.
//!
//! A cover's colour ([`Covers::color`]) is worked out from the hash-verified
//! original picture, kept in `library.db` (`image.dominant_color`), and cached
//! beside the covers as `{imageId}.color`: the dominant hue of the picture,
//! `"none"` for a grey picture, or `"failed"` for bytes that cannot be decoded.
//! A background pass fills missing colours after start-up and after scans or
//! portrait imports; page open keeps the same measurement path as a fallback.
//! Previously stored colours and `.color` files stay as they are.

mod pictures;

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ritornel_contract::{DominantColor, IMAGE_SIZES, Id};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};

use self::pictures::Pictures;
pub use self::pictures::{FetchedPicture, PICTURE_BUDGET};
use crate::library_store::Write;
use crate::{Catalog, Error, ServerStore};

/// Why a cover could not be served.
#[derive(Debug)]
pub enum CoverError {
    /// No picture has that ID, or none of the files it came with still has
    /// it.
    NotFound,
    /// The size is not one of [`IMAGE_SIZES`].
    BadSize,
    /// Reading the library failed.
    Engine(Error),
    /// The picture's bytes could not be read as an image, or the cache
    /// could not be written.
    Failed(String),
}

impl fmt::Display for CoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("no such cover"),
            Self::BadSize => f.write_str("not a size covers are served at"),
            Self::Engine(error) => error.fmt(f),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for CoverError {}

impl From<Error> for CoverError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

/// Where in a file a picture is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Embedded in the audio file.
    Embedded,
    /// A folder image by its path relative to the audio folder.
    FolderImage(String),
    /// The file is the picture: a portrait in a picture folder.
    Whole,
}

/// Where a picture's bytes may be read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The file the picture came with: its root, by name, and its path
    /// in it. A picture folder is a root of its own.
    pub root: String,
    /// The path of the file, relative to the root.
    pub path: String,
    /// Where in the file the picture is.
    pub place: Place,
    /// The hash the scan recorded the picture by: what was read must
    /// have it.
    pub hash: Vec<u8>,
}

/// How long each step of rendering a cover took, for the server's log and
/// for measuring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timings {
    /// Finding where the picture is.
    pub lookup_us: u64,
    /// Reading its bytes.
    pub read_us: u64,
    /// Decoding them.
    pub decode_us: u64,
    /// Scaling and writing the JPEG.
    pub resize_us: u64,
    /// Writing the cache file.
    pub store_us: u64,
}

/// A cover ready to send.
#[derive(Debug)]
pub struct Rendered {
    /// The JPEG.
    pub bytes: Vec<u8>,
    /// What it cost.
    pub timings: Timings,
}

/// What the cover cache knows about a picture's dominant colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedColor {
    /// A dominant colour was measured.
    Color(DominantColor),
    /// The picture was decoded and is close to grey all over.
    None,
    /// The picture's hash-verified bytes could not be decoded.
    Failed,
}

/// Result of measuring a picture's dominant colour without writing to `library.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorOutcome {
    /// Already stored in `library.db`.
    AlreadyStored(DominantColor),
    /// Measured (or read from the cover cache) and ready to store in `library.db`.
    Measured(DominantColor),
    /// Decoded and close to grey all over (nothing to store in `library.db`).
    None,
    /// Source bytes matched the stored hash, but could not be decoded.
    Failed,
    /// No readable source file currently holds the picture's bytes.
    NotFound,
}

/// The cover cache: `covers/`, `pictures/` and `tmp/` under the cache root.
#[derive(Debug, Clone)]
pub struct Covers {
    covers: PathBuf,
    pictures: Pictures,
    tmp: PathBuf,
}

impl Covers {
    /// The cache under `cache_root`, made if it is missing. What is left in
    /// `tmp/` from a run that stopped part-way is swept.
    pub fn new(cache_root: &Path) -> Result<Self, CoverError> {
        let covers = cache_root.join("covers");
        let pictures = cache_root.join("pictures");
        let tmp = cache_root.join("tmp");
        for dir in [&covers, &pictures, &tmp] {
            std::fs::create_dir_all(dir)
                .map_err(|error| CoverError::Failed(format!("{}: {error}", dir.display())))?;
        }
        if let Ok(left) = std::fs::read_dir(&tmp) {
            for entry in left.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(Self {
            covers,
            pictures: Pictures::new(pictures),
            tmp,
        })
    }

    /// Removes every cover and colour kept: they are of a library this
    /// server no longer has.
    pub fn clear(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.covers)? {
            match std::fs::remove_file(entry?.path()) {
                // One being written, and moved into place or let go since.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                removed => removed?,
            }
        }
        Ok(())
    }

    /// Where the cover `art` at `size` is kept, whether or not it is there.
    pub fn path(&self, art: Id, size: u32) -> PathBuf {
        self.covers.join(format!("{art}-{size}.jpg"))
    }

    /// Whether `bytes` begins with a JPEG SOI marker (`FF D8`) and ends with
    /// an EOI marker (`FF D9`). Guards the rebuildable cache against truncated
    /// or empty files left after a crash.
    pub fn is_complete_jpeg(bytes: &[u8]) -> bool {
        bytes.len() >= 4 && bytes.starts_with(&[0xFF, 0xD8]) && bytes.ends_with(&[0xFF, 0xD9])
    }

    /// The cover `art` at `size`, if the cache has a complete JPEG for it.
    /// Truncated or empty files are treated as a miss so callers re-render and
    /// replace them atomically without racing a concurrent repair.
    pub fn cached(&self, art: Id, size: u32) -> Option<Vec<u8>> {
        let bytes = std::fs::read(self.path(art, size)).ok()?;
        Self::is_complete_jpeg(&bytes).then_some(bytes)
    }

    /// Where the cover `art` at `size` is kept, if the cache holds a complete
    /// JPEG for it. Truncated or empty files are treated as a miss.
    pub fn cached_path(&self, art: Id, size: u32) -> Option<PathBuf> {
        let path = self.path(art, size);
        let bytes = std::fs::read(&path).ok()?;
        Self::is_complete_jpeg(&bytes).then_some(path)
    }

    /// Where the colour of `art` is kept, whether or not it is there.
    fn color_path(&self, art: Id) -> PathBuf {
        self.covers.join(format!("{art}.color"))
    }

    /// What the cache has recorded for `art`'s colour. Requires the trailing
    /// newline written by `store_color` and [`Self::mark_color_failed`]
    /// so a truncated prefix (such as `"212 8"` from `"212 80\n"`) is never
    /// mistaken for a valid colour.
    pub fn cached_color_state(&self, art: Id) -> Option<CachedColor> {
        let text = std::fs::read_to_string(self.color_path(art)).ok()?;
        let line = text.strip_suffix('\n')?;
        let mut parts = line.split(' ');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("none"), None, None) => Some(CachedColor::None),
            (Some("failed"), None, None) => Some(CachedColor::Failed),
            (Some(hue), Some(saturation), None) => {
                let hue: u16 = hue.parse().ok()?;
                let saturation: u8 = saturation.parse().ok()?;
                (hue < 360 && saturation <= 100)
                    .then_some(CachedColor::Color(DominantColor { hue, saturation }))
            }
            _ => None,
        }
    }

    /// The colour of `art`, if the cache has worked it out: `Some(None)` for a
    /// picture that is close to grey or could not be decoded.
    pub fn cached_color(&self, art: Id) -> Option<Option<DominantColor>> {
        self.cached_color_state(art).map(|state| match state {
            CachedColor::Color(color) => Some(color),
            CachedColor::None | CachedColor::Failed => None,
        })
    }

    /// Resolves `art`'s dominant colour from `library.db`, its cached `.color`
    /// file, or the hash-verified original picture without writing it to
    /// `library.db`.
    pub fn measure_color(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        art: Id,
    ) -> Result<ColorOutcome, CoverError> {
        if let Some(color) = library.image_color(art)? {
            return Ok(ColorOutcome::AlreadyStored(color));
        }
        match self.cached_color_state(art) {
            Some(CachedColor::Color(color)) => return Ok(ColorOutcome::Measured(color)),
            Some(CachedColor::None) => return Ok(ColorOutcome::None),
            Some(CachedColor::Failed) => return Ok(ColorOutcome::Failed),
            None => {}
        }
        match self.color_in(art, || self.original(library, servers, art, &mut 0)) {
            Ok(Some(color)) => Ok(ColorOutcome::Measured(color)),
            Ok(None) => Ok(ColorOutcome::None),
            Err(CoverError::NotFound) => Ok(ColorOutcome::NotFound),
            Err(CoverError::Failed(_)) => Ok(ColorOutcome::Failed),
            Err(error) => Err(error),
        }
    }

    /// The colour of `art`: from `library.db`, the `.color` cache, or its
    /// hash-verified source, and kept. `Ok(None)` for a picture that is close
    /// to grey all over.
    pub fn color(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        art: Id,
    ) -> Result<Option<DominantColor>, CoverError> {
        match self.measure_color(library, servers, art)? {
            ColorOutcome::AlreadyStored(color) => Ok(Some(color)),
            ColorOutcome::Measured(color) => {
                library.remember_image_color(art, color)?;
                Ok(Some(color))
            }
            ColorOutcome::None => Ok(None),
            ColorOutcome::NotFound => Err(CoverError::NotFound),
            ColorOutcome::Failed => Err(CoverError::Failed(
                "the picture could not be decoded".to_owned(),
            )),
        }
    }

    /// The colour of `art`, worked out from the first of `sources` that
    /// still has the picture, read from the roots this server has a path
    /// for, `roots`, and kept. It reads a file and decodes it whole, so it
    /// is for a thread that may wait: the server runs it on a cover thread.
    pub fn color_from(
        &self,
        art: Id,
        roots: &[(String, String)],
        sources: &[Source],
    ) -> Result<Option<DominantColor>, CoverError> {
        self.color_in(art, || {
            let read = sources.iter().find_map(|source| read_source(roots, source));
            read.ok_or(CoverError::NotFound)
        })
    }

    /// The colour of `art`, as [`color_from`](Self::color_from) has it, from the
    /// bytes that `read` gives.
    fn color_in(
        &self,
        art: Id,
        read: impl FnOnce() -> Result<Vec<u8>, CoverError>,
    ) -> Result<Option<DominantColor>, CoverError> {
        match self.cached_color_state(art) {
            Some(CachedColor::Color(color)) => return Ok(Some(color)),
            Some(CachedColor::None) => return Ok(None),
            Some(CachedColor::Failed) => {
                return Err(CoverError::Failed(
                    "the picture could not be decoded".to_owned(),
                ));
            }
            None => {}
        }
        match color_of_bytes(&read()?) {
            Ok(color) => {
                self.store_color(art, color);
                Ok(color)
            }
            Err(error) => {
                self.mark_color_failed(art);
                Err(error)
            }
        }
    }

    /// Keeps a colour worked out. A cache that cannot be written loses
    /// nothing: the colour is worked out again next time.
    fn store_color(&self, art: Id, color: Option<DominantColor>) {
        let text = match color {
            Some(color) => format!("{} {}\n", color.hue, color.saturation),
            None => "none\n".to_owned(),
        };
        let _ = self.store_file(&self.color_path(art), text.as_bytes());
    }

    /// Remembers in the cover cache that `art`'s hash-verified bytes could not
    /// be decoded, so future passes and page opens do not retry it forever.
    ///
    /// This marker is permanent until the cover cache is cleared, so a picture
    /// marked by a build without its decoder stays uncoloured after an upgrade
    /// that adds the decoder.
    pub fn mark_color_failed(&self, art: Id) {
        let _ = self.store_file(&self.color_path(art), b"failed\n");
    }

    /// The bytes of `art`: from a file of the library, or else as it was
    /// downloaded. `lookup_us` is how long it took to find the files.
    fn original(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        art: Id,
        lookup_us: &mut u64,
    ) -> Result<Vec<u8>, CoverError> {
        let started = std::time::Instant::now();
        let sources = library.picture_sources(art)?;
        *lookup_us = micros(started);
        if !sources.is_empty() {
            let roots = servers.roots()?;
            let mut read = sources.iter();
            if let Some(bytes) = read.find_map(|source| read_source(&roots, source)) {
                return Ok(bytes);
            }
        }
        self.fetched(library, servers, art)?
            .ok_or(CoverError::NotFound)
    }

    /// Makes the cover `art` at `size` from its source, keeps it in the
    /// cache, and returns it.
    pub fn render(
        &self,
        library: &Catalog,
        servers: &ServerStore,
        art: Id,
        size: u32,
    ) -> Result<Rendered, CoverError> {
        if !IMAGE_SIZES.contains(&size) {
            return Err(CoverError::BadSize);
        }
        let mut timings = Timings::default();
        let started = std::time::Instant::now();
        let original = self.original(library, servers, art, &mut timings.lookup_us)?;
        timings.read_us = micros(started).saturating_sub(timings.lookup_us);
        let started = std::time::Instant::now();
        let decoded = decode(&original).map_err(|error| {
            CoverError::Failed(format!("the picture could not be decoded: {error}"))
        })?;
        timings.decode_us = micros(started);
        let started = std::time::Instant::now();
        let scaled = ritornel_audio::cover::scale_image(std::borrow::Cow::Borrowed(&decoded), size);
        let bytes = ritornel_audio::cover::encode_jpeg(&scaled).map_err(|error| {
            CoverError::Failed(format!("the cover could not be written: {error}"))
        })?;
        timings.resize_us = micros(started);
        // The colour, from the decoded picture, the first time.
        if self.cached_color(art).is_none() {
            self.store_color(art, color_of(&decoded));
        }
        let started = std::time::Instant::now();
        self.store(art, size, &bytes)?;
        timings.store_us = micros(started);
        Ok(Rendered { bytes, timings })
    }

    /// Writes a cover in `tmp/` and renames it into place.
    fn store(&self, art: Id, size: u32, bytes: &[u8]) -> Result<(), CoverError> {
        self.store_file(&self.path(art, size), bytes)
    }

    /// Writes a rebuildable cache file in `tmp/` and renames it to `path`.
    /// Skips `sync_all`: readers validate JPEG SOI/EOI markers (and the
    /// trailing newline on `.color` files) and treat truncated files as a miss.
    fn store_file(&self, path: &Path, bytes: &[u8]) -> Result<(), CoverError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp = self.tmp.join(format!(
            "{name}-{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let failed =
            |error: std::io::Error| CoverError::Failed(format!("the cover cache: {error}"));
        let mut file = std::fs::File::create(&tmp).map_err(failed)?;
        file.write_all(bytes).map_err(failed)?;
        drop(file);
        std::fs::rename(&tmp, path).map_err(|error| {
            let _ = std::fs::remove_file(&tmp);
            failed(error)
        })
    }
}

fn micros(since: std::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// The side of the square a picture is shrunk to before its colour is
/// sampled.
const COLOR_SIDE: u32 = 24;

/// The colour a picture is mostly made of: shrunk to 24 pixels square, each
/// pixel counts by how coloured it is (grey, near black and near white count
/// for nothing), and the hue is the middle of the twelfth of the colour
/// wheel that has the most, with the colour's strength there. `None` for a
/// picture that is close to grey all over.
pub(crate) fn color_of(decoded: &image::DynamicImage) -> Option<DominantColor> {
    let small = decoded.thumbnail_exact(COLOR_SIDE, COLOR_SIDE).to_rgb8();
    color_of_pixels(small.pixels().map(|pixel| pixel.0))
}

/// [`color_of`], from pixels already shrunk.
fn color_of_pixels(pixels: impl Iterator<Item = [u8; 3]>) -> Option<DominantColor> {
    // For each twelfth: its weight, and the weighted sums of the hue's sine
    // and cosine and of the saturation.
    let mut buckets = [[0.0_f64; 4]; 12];
    let (mut total, mut count) = (0.0_f64, 0_u32);
    for [r, g, b] in pixels {
        count += 1;
        let (hue, lightness, saturation) = hls(
            f64::from(r) / 255.0,
            f64::from(g) / 255.0,
            f64::from(b) / 255.0,
        );
        let weight = saturation * (1.0 - (2.0 * lightness - 1.0).abs());
        if weight < 0.04 {
            continue;
        }
        let twelfth = ((hue * 12.0) as usize) % 12;
        let angle = hue * std::f64::consts::TAU;
        if let Some(bucket) = buckets.get_mut(twelfth) {
            bucket[0] += weight;
            bucket[1] += weight * angle.sin();
            bucket[2] += weight * angle.cos();
            bucket[3] += weight * saturation;
        }
        total += weight;
    }
    let best = buckets
        .iter()
        .copied()
        .max_by(|a, b| a[0].total_cmp(&b[0]))?;
    if count == 0 || total / f64::from(count) < 0.018 || best[0] <= 0.0 {
        return None;
    }
    let hue = (best[1].atan2(best[2]).to_degrees() + 360.0) % 360.0;
    Some(DominantColor {
        hue: (hue.round() as u16) % 360,
        saturation: (100.0 * best[3] / best[0]).round().clamp(0.0, 100.0) as u8,
    })
}

/// Hue, lightness and saturation, each from 0 to 1, as Python's
/// `colorsys.rgb_to_hls` gives them.
fn hls(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lightness = (max + min) / 2.0;
    if max == min {
        return (0.0, lightness, 0.0);
    }
    let range = max - min;
    let saturation = if lightness <= 0.5 {
        range / (max + min)
    } else {
        range / (2.0 - max - min)
    };
    let (rc, gc, bc) = ((max - r) / range, (max - g) / range, (max - b) / range);
    let hue = if r == max {
        bc - gc
    } else if g == max {
        2.0 + rc - bc
    } else {
        4.0 + gc - rc
    };
    ((hue / 6.0).rem_euclid(1.0), lightness, saturation)
}

/// Packs a [`DominantColor`] into the `image.dominant_color` integer encoding:
/// hue in degrees above the low byte, saturation (0–100) in the low byte.
pub const fn pack_color(color: DominantColor) -> i64 {
    ((color.hue as i64) << 8) | (color.saturation as i64)
}

/// Computes the dominant colour of encoded image bytes using the same bounded
/// decode and sampling as [`Covers::color`]. Returns `Ok(None)` for a picture
/// that is close to grey all over.
pub fn color_of_bytes(bytes: &[u8]) -> Result<Option<DominantColor>, CoverError> {
    let decoded = decode(bytes).map_err(|error| {
        CoverError::Failed(format!("the picture could not be decoded: {error}"))
    })?;
    Ok(color_of(&decoded))
}

/// The picture `bytes` hold, in whichever format they are. One whose header
/// says it is larger than a cover is, is refused before it is decoded: a few
/// bytes can claim any size.
pub fn decode(bytes: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    ritornel_audio::cover::decode(bytes)
}

/// The image scaled to fit `size` on its longer side, never up, as a JPEG.
pub fn scale(decoded: &image::DynamicImage, size: u32) -> Result<Vec<u8>, CoverError> {
    ritornel_audio::cover::scale_jpeg(std::borrow::Cow::Borrowed(decoded), size)
        .map_err(|error| CoverError::Failed(format!("the cover could not be written: {error}")))
}

/// The picture's bytes from one source, if that source still has them.
/// `roots` are the roots this server has a path for. Each file is opened as
/// the scan opens it, so no link put in place of a folder since leads the
/// read out of its root, and none is read past the size a scan reads.
fn read_source(roots: &[(String, String)], source: &Source) -> Option<Vec<u8>> {
    let (_, root) = roots.iter().find(|(name, _)| *name == source.root)?;
    let root = Path::new(root);
    let same = |bytes: &Vec<u8>| blake3::hash(bytes).as_bytes().as_slice() == source.hash;
    match &source.place {
        Place::FolderImage(name) => {
            let image = crate::local_art::path(&source.path, name)?;
            crate::artist_pictures::read_inside(
                root,
                &image,
                crate::media::MAX_PICTURE_BYTES as u64,
            )
            .ok()
            .filter(same)
        }
        // A portrait is read as it was imported: inside its folder, a
        // regular file of bounded size.
        Place::Whole => crate::artist_pictures::read_inside(
            root,
            &source.path,
            crate::artist_pictures::PORTRAIT_CAP,
        )
        .ok()
        .filter(same),
        Place::Embedded => crate::media::embedded_picture(root, &source.path, &source.hash),
    }
}

/// What the `image` row of a picture has.
#[derive(Debug, Clone)]
pub(crate) struct NewImage {
    /// The BLAKE3 hash of its bytes.
    pub(crate) hash: [u8; 32],
    pub(crate) mime: String,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) bytes: i64,
    /// Its colour, [packed](pack_color), where that was worked out.
    pub(crate) color: Option<i64>,
}

/// The `image` row of a picture, made if the library has none with its hash. One
/// without a colour is given it.
pub(crate) fn image_row(write: &Write<'_>, image: &NewImage) -> Result<i64, Error> {
    let (connection, rev) = (write.connection(), write.rev());
    let existing: Option<i64> = connection
        .prepare_cached("SELECT id FROM image WHERE content_hash = ?1")?
        .query_row([image.hash], |row| row.get("id"))
        .optional()?;
    if let Some(row) = existing {
        if let Some(color) = image.color {
            connection
                .prepare_cached(
                    "UPDATE image SET dominant_color = ?2, rev = ?3
                     WHERE id = ?1 AND dominant_color IS NULL",
                )?
                .execute((row, color, rev))?;
        }
        return Ok(row);
    }
    connection
        .prepare_cached(
            "INSERT INTO image
               (public_uuid, content_hash, dominant_color, mime_type, width, height, size_bytes,
                rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?
        .execute((
            write.new_id()?.as_bytes(),
            image.hash,
            image.color,
            &image.mime,
            image.width,
            image.height,
            image.bytes,
            rev,
        ))?;
    Ok(connection.last_insert_rowid())
}

/// The ID of the picture of this row, which clients ask for it by.
pub(crate) fn image_id(connection: &Connection, image: i64) -> Result<Id, Error> {
    let id = connection
        .prepare_cached("SELECT public_uuid FROM image WHERE id = ?1")?
        .query_row([image], |row| row.get("public_uuid"))?;
    Ok(Id::from_bytes(id))
}

/// Whether the picture `p` is an artist's portrait, or in a file as that is now. One
/// that only an earlier revision had, or a file that is gone, can be read nowhere.
pub(crate) const HAS_A_FILE: &str = "(
    EXISTS (SELECT 1 FROM artist_image ap WHERE ap.image_id = p.id)
    OR EXISTS (
      SELECT 1 FROM revision_image rp JOIN source_item si ON si.current_revision_id = rp.revision_id
      WHERE rp.image_id = p.id AND si.retired_at_ms IS NULL AND si.missing_since_ms IS NULL))";

impl Catalog {
    /// The durable hue and saturation of an image, once measured.
    pub fn image_color(&self, art: Id) -> Result<Option<DominantColor>, Error> {
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT dominant_color >> 8, dominant_color & 255 FROM image
                     WHERE public_uuid = ?1 AND dominant_color IS NOT NULL",
                    [art.as_bytes()],
                    |row| {
                        Ok(DominantColor {
                            hue: row.get(0)?,
                            saturation: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Returns up to `limit` live pictures with `id > after_id` that still lack
    /// a stored `dominant_color`, ordered by `id`. Only pictures referenced by
    /// a live artist portrait or a current, non-retired, non-missing source
    /// item are returned.
    pub fn images_without_color(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Id)>, Error> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(|db| {
            let mut statement = db.prepare_cached(&format!(
                "SELECT p.id, p.public_uuid
                 FROM image p
                 WHERE p.id > ?1 AND p.dominant_color IS NULL AND {HAS_A_FILE}
                 ORDER BY p.id
                 LIMIT ?2",
            ))?;
            let mut rows = statement.query((after_id, limit))?;
            let mut pending = Vec::new();
            while let Some(row) = rows.next()? {
                let id: i64 = row.get("id")?;
                let uuid: [u8; 16] = row.get("public_uuid")?;
                pending.push((id, Id::from_bytes(uuid)));
            }
            Ok(pending)
        })
    }

    /// Stores a measured color once, stamping the image with its library revision.
    fn remember_image_color(&self, art: Id, color: DominantColor) -> Result<(), Error> {
        let _ = self.remember_image_colors(vec![(art, color)])?;
        Ok(())
    }

    /// Stores a batch of measured colours in one library transaction, skipping
    /// any image that already has a stored colour. Returns the number of rows
    /// updated.
    pub fn remember_image_colors(&self, colors: Vec<(Id, DominantColor)>) -> Result<usize, Error> {
        if colors.is_empty() {
            return Ok(0);
        }
        let request = crate::WriteRequest {
            method: "image.color",
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked();
        match self.write(scoped, move |write| {
            let rev = write.rev();
            let mut statement = write.connection().prepare_cached(
                "UPDATE image SET dominant_color = ?2, rev = ?3
                 WHERE public_uuid = ?1 AND dominant_color IS NULL",
            )?;
            let mut changed = 0usize;
            for (art, color) in colors {
                changed += statement.execute((art.as_bytes(), pack_color(color), rev))?;
            }
            if changed == 0 {
                return Err(Error::Unchanged);
            }
            Ok(changed.to_string())
        }) {
            Ok(written) => Ok(written.result_json.parse::<usize>().unwrap_or(0)),
            Err(Error::Unchanged | Error::NotTheHub { .. }) => Ok(0),
            Err(Error::Sqlite(e))
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ReadOnly) =>
            {
                Ok(0)
            }
            Err(error) => Err(error),
        }
    }

    /// Read the original bytes of the first available source matching the artwork digest.
    /// What a device is sent comes from here, so it never reads a downloaded picture.
    pub fn original_cover(
        &self,
        art: Id,
        roots: &[(String, String)],
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .picture_sources(art)?
            .iter()
            .find_map(|source| read_source(roots, source)))
    }

    /// Where the picture `art` may be read from, best first: an artist's
    /// portrait in a picture folder, by `artist_image_image`, then the
    /// files it came with that are still there, folder images before
    /// embedded ones, by `revision_image_image`.
    pub fn picture_sources(&self, art: Id) -> Result<Vec<Source>, Error> {
        self.read(move |connection: &Connection| {
            let mut sources = Vec::new();
            let mut statement = connection.prepare_cached(
                "SELECT f.name, ap.path, p.content_hash
                 FROM image p
                 JOIN artist_image ap ON ap.image_id = p.id
                 JOIN source f ON f.id = ap.folder_id
                 WHERE p.public_uuid = ?1
                 ORDER BY ap.id
                 LIMIT 8",
            )?;
            let mut rows = statement.query([art.as_bytes()])?;
            while let Some(row) = rows.next()? {
                sources.push(Source {
                    root: row.get(0)?,
                    path: row.get(1)?,
                    place: Place::Whole,
                    hash: row.get(2)?,
                });
            }
            let mut statement = connection.prepare_cached(
                "SELECT lr.name, si.provider_key, rp.file_name, p.content_hash
                 FROM image p
                 JOIN revision_image rp ON rp.image_id = p.id
                 JOIN source_item_revision sr ON sr.id = rp.revision_id
                 JOIN source_item si ON si.current_revision_id = sr.id AND si.id = sr.source_item_id
                 JOIN source src ON src.id = si.source_id
                 JOIN source lr ON lr.id = src.root_id
                 WHERE p.public_uuid = ?1
                   AND si.retired_at_ms IS NULL
                   AND si.missing_since_ms IS NULL
                 ORDER BY rp.source_kind DESC, rp.id",
            )?;
            let mut rows = statement.query([art.as_bytes()])?;
            let mut locations = std::collections::HashSet::new();
            while let Some(row) = rows.next()? {
                let folder_image: Option<String> = row.get(2)?;
                let root: String = row.get(0)?;
                let path: String = row.get(1)?;
                let location = match &folder_image {
                    Some(name) => {
                        let Some(image) = crate::local_art::path(&path, name) else {
                            continue;
                        };
                        image
                    }
                    None => path.clone(),
                };
                if !locations.insert((root.clone(), location)) {
                    continue;
                }
                sources.push(Source {
                    root,
                    path,
                    place: folder_image.map_or(Place::Embedded, Place::FolderImage),
                    hash: row.get(3)?,
                });
                if locations.len() == 8 {
                    break;
                }
            }
            Ok(sources)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::color_of_pixels;

    #[test]
    fn a_colour_is_the_hue_a_picture_has_most_of_and_grey_has_none() {
        // All one red.
        let red = color_of_pixels(std::iter::repeat_n([200, 30, 30], 576)).unwrap();
        assert_eq!(red.hue, 0);
        assert!(red.saturation > 60, "{red:?}");
        // Mostly a blue, some grey and a little orange: the blue wins, and the
        // grey counts for nothing.
        let pixels = std::iter::repeat_n([40, 70, 180], 300)
            .chain(std::iter::repeat_n([128, 128, 128], 200))
            .chain(std::iter::repeat_n([230, 140, 40], 76));
        let blue = color_of_pixels(pixels).unwrap();
        assert!((220..=232).contains(&blue.hue), "{blue:?}");
        // Grey, near black and near white have no colour.
        assert_eq!(
            color_of_pixels(std::iter::repeat_n([90, 90, 92], 576)),
            None
        );
        assert_eq!(color_of_pixels(std::iter::repeat_n([3, 2, 4], 576)), None);
        assert_eq!(
            color_of_pixels(std::iter::repeat_n([252, 253, 251], 576)),
            None
        );
        assert_eq!(color_of_pixels(std::iter::empty()), None);
    }
}
