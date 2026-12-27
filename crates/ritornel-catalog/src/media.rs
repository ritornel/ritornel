//! Filesystem side of a scan. Tags and packets come from the same open file.
pub use ritornel_audio::audio_end;
test_helper! { use ritornel_audio::{MAX_PICTURE_BYTES, UNAVAILABLE}; }
use ritornel_audio::{failed, io_failed, picture, probe};
use ritornel_contract::DominantColor;
use ritornel_domain::payload::{FolderImage, PAYLOAD_VERSION, Payload, ReadError};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::panic::AssertUnwindSafe;
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use symphonia::core::{formats::probe::Hint, io::MediaSource};

/// Maximum number of pictures decoded concurrently for dominant colour during a
/// scan. Caps concurrent decoded image buffers regardless of scan worker count.
pub(crate) const MAX_SCAN_COLOR_DECODES: usize = 2;

/// Shared picture-colour state held for the duration of a scan.
///
/// Reserving a hash under `seen` with `None` before decoding ensures at most
/// one worker measures any given picture hash, while `active`/`available` caps
/// how many distinct pictures decode concurrently.
#[derive(Debug)]
pub(crate) struct ScanColors {
    seen: Mutex<HashMap<String, Option<DominantColor>>>,
    active: Mutex<usize>,
    available: Condvar,
    max_concurrent: usize,
    #[cfg(test)]
    decodes: AtomicUsize,
    #[cfg(test)]
    panic_on_decode: bool,
}

impl ScanColors {
    /// Creates an empty scan colour tracker.
    pub(crate) fn new() -> Self {
        Self {
            seen: Mutex::new(HashMap::new()),
            active: Mutex::new(0),
            available: Condvar::new(),
            max_concurrent: MAX_SCAN_COLOR_DECODES,
            #[cfg(test)]
            decodes: AtomicUsize::new(0),
            #[cfg(test)]
            panic_on_decode: false,
        }
    }

    #[cfg(test)]
    fn panicking() -> Self {
        let mut colors = Self::new();
        colors.panic_on_decode = true;
        colors
    }

    /// Marks hashes that already have a stored colour in `library.db` so the
    /// scan skips re-decoding them.
    pub(crate) fn seed_known(&mut self, hashes: impl IntoIterator<Item = String>) {
        if let Ok(seen) = self.seen.get_mut() {
            for hash in hashes {
                seen.entry(hash).or_insert(None);
            }
        }
    }

    /// Reserves `hash` under the lock and decodes `bytes` once if no worker has
    /// claimed or measured it yet. Other workers encountering the same hash
    /// return immediately without decoding. Any decoder panic is contained so
    /// the track scans normally without a colour.
    pub(crate) fn measure_if_unseen(&self, hash: &str, bytes: &[u8]) {
        {
            let Ok(mut seen) = self.seen.lock() else {
                return;
            };
            if seen.contains_key(hash) {
                return;
            }
            seen.insert(hash.to_owned(), None);
        }
        let permit = self.acquire_permit();
        #[cfg(test)]
        self.decodes.fetch_add(1, Ordering::Relaxed);
        let color = std::panic::catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            if self.panic_on_decode {
                panic!("injected colour decoder panic");
            }
            crate::covers::color_of_bytes(bytes).ok().flatten()
        }))
        .ok()
        .flatten();
        drop(permit);
        if let Some(color) = color
            && let Ok(mut seen) = self.seen.lock()
        {
            seen.insert(hash.to_owned(), Some(color));
        }
    }

    /// Copies the recorded colour entries for `hashes` under a single lock.
    pub(crate) fn copy_for<'a>(
        &self,
        hashes: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, Option<DominantColor>> {
        let Ok(seen) = self.seen.lock() else {
            return HashMap::new();
        };
        let mut needed = HashMap::new();
        for hash in hashes {
            if let Some(&color) = seen.get(hash) {
                needed.insert(hash.to_owned(), color);
            }
        }
        needed
    }

    #[cfg(test)]
    pub(crate) fn decode_count(&self) -> usize {
        self.decodes.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn get(&self, hash: &str) -> Option<Option<DominantColor>> {
        self.seen.lock().ok()?.get(hash).copied()
    }

    fn acquire_permit(&self) -> Option<DecodePermit<'_>> {
        let mut active = self.active.lock().ok()?;
        while *active >= self.max_concurrent {
            active = self.available.wait(active).ok()?;
        }
        *active += 1;
        Some(DecodePermit { colors: self })
    }
}

struct DecodePermit<'a> {
    colors: &'a ScanColors,
}

impl Drop for DecodePermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.colors.active.lock() {
            *active = active.saturating_sub(1);
            self.colors.available.notify_one();
        }
    }
}

/// The file names, without their extension, of a folder's own image.
const FOLDER_IMAGE_STEMS: [&str; 3] = ["cover", "folder", "front"];

/// The extensions of a folder's own image.
const FOLDER_IMAGE_EXTENSIONS: [&str; 3] = ["jpg", "jpeg", "png"];

/// More extensions of a folder's own image. One of these comes after every
/// image with one of the others, so it never takes the place of a cover a
/// folder has in them.
const LATER_IMAGE_EXTENSIONS: [&str; 3] = ["gif", "webp", "bmp"];

/// Whether a file of this name is a folder's own image.
pub(crate) fn is_folder_image(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.rsplit_once('.').is_some_and(|(stem, extension)| {
        FOLDER_IMAGE_STEMS.contains(&stem)
            && (FOLDER_IMAGE_EXTENSIONS.contains(&extension)
                || LATER_IMAGE_EXTENSIONS.contains(&extension))
    })
}

/// What a folder's images are ordered by. The first is the folder's cover.
pub(crate) fn folder_image_order(path: &str) -> (bool, &str) {
    let later = path.rsplit_once('.').is_some_and(|(_, extension)| {
        LATER_IMAGE_EXTENSIONS
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    (later, path)
}

/// A file with its trailing tags hidden, so that the demuxer's frame
/// scanner never reads an ID3v1, APEv2 or Lyrics3 tag as audio. It reads
/// through the same open file the tags were read from, keeping a place of
/// its own in it.
struct Bounded {
    file: Arc<File>,
    at: u64,
    len: u64,
}

impl Bounded {
    /// The first `len` bytes of `file`, from its start.
    fn of(file: &Arc<File>, len: u64) -> Self {
        Self {
            file: Arc::clone(file),
            at: 0,
            len,
        }
    }
}

impl Read for Bounded {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let left = usize::try_from(self.len.saturating_sub(self.at)).unwrap_or(usize::MAX);
        let take = buffer.len().min(left);
        match buffer.get_mut(..take) {
            Some(buffer) if take > 0 => {
                let read = crate::platform::read_at(&self.file, buffer, self.at)?;
                self.at += read as u64;
                Ok(read)
            }
            _ => Ok(0),
        }
    }
}

impl Seek for Bounded {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let from = |base: u64, offset: i64| {
            base.checked_add_signed(offset).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "a seek before the start")
            })
        };
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::End(offset) => from(self.len, offset)?,
            SeekFrom::Current(offset) => from(self.at, offset)?,
        };
        Ok(self.at)
    }
}

impl MediaSource for Bounded {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// The bytes of the picture embedded in the file at `rel` under `root` whose
/// hash is `hash`, if the file still has it. It is the scan's reader, and
/// opens the file as the scan does ([`open_under`](crate::walk::open_under)),
/// so it finds what a scan recorded, in any container the scan reads, and
/// nothing outside the root.
pub(crate) fn embedded_picture(root: &Path, rel: &str, hash: &[u8]) -> Option<Vec<u8>> {
    let mut hint = Hint::new();
    if let Some(extension) = Path::new(rel)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        hint.with_extension(extension);
    }
    let file = crate::walk::open_under(root, rel).ok()?;
    ritornel_audio::embedded_picture(probe(Box::new(file), &hint).ok()?.as_mut(), hash)
}

/// What reading one folder image found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FolderImageRead {
    /// The image was read and is within [`MAX_PICTURE_BYTES`].
    Read(FolderImage),
    /// The image is gone, is no longer a regular file under the root, or grew
    /// past [`MAX_PICTURE_BYTES`].
    Absent,
    /// The image could not be opened or read now (for example permission
    /// denied, a file lock, or another I/O error).
    Unavailable { name: String, message: String },
}

/// A folder's own image, the file at `rel` under `root`, read whole to hash
/// it, as [`read_under`](crate::walk::read_under) reads it. One larger than
/// [`MAX_PICTURE_BYTES`] is [`FolderImageRead::Absent`], as a picture that
/// large in a file is, and no more of it than that is read.
#[cfg(test)]
pub(crate) fn read_folder_image(root: &Path, rel: &str, mtime_ms: i64) -> FolderImageRead {
    folder_image(root, rel, mtime_ms, MAX_PICTURE_BYTES, None)
}

/// Reads a folder's own image at `rel` under `root` up to [`MAX_PICTURE_BYTES`],
/// recording its dominant colour in `colors` the first time a hash is seen.
pub(crate) fn read_folder_image_with_color(
    root: &Path,
    rel: &str,
    mtime_ms: i64,
    colors: &ScanColors,
) -> FolderImageRead {
    folder_image(root, rel, mtime_ms, MAX_PICTURE_BYTES, Some(colors))
}

/// [`read_folder_image_with_color`], with `cap` as the largest image kept.
fn folder_image(
    root: &Path,
    rel: &str,
    mtime_ms: i64,
    cap: usize,
    colors: Option<&ScanColors>,
) -> FolderImageRead {
    let name = crate::walk::file_name(rel);
    match crate::walk::read_under(root, rel, cap as u64) {
        Ok(bytes) if bytes.len() > cap => FolderImageRead::Absent,
        Ok(bytes) => {
            let pic = picture(&bytes, None, None, None);
            if let Some(colors) = colors {
                colors.measure_if_unseen(&pic.hash, &bytes);
            }
            FolderImageRead::Read(FolderImage {
                name: name.to_owned(),
                mtime_ms,
                picture: pic,
            })
        }
        Err(error)
            if crate::platform::entry_missing(&error)
                || crate::platform::met_a_link(&error)
                || error.kind() == std::io::ErrorKind::InvalidInput =>
        {
            FolderImageRead::Absent
        }
        Err(error) => FolderImageRead::Unavailable {
            name: name.to_owned(),
            message: error.to_string(),
        },
    }
}

/// Reads the audio of the file at `rel` under `root` into `payload`: the
/// container, the tags, the pictures and the audio with its hash, under the
/// size and time the open file has. A file that cannot be opened, as
/// [`open_under`](crate::walk::open_under) opens it, is unavailable: it was
/// not reached, so nothing is known of it. The file is opened once, and the
/// tags and the hash are both read from that open file, so a file replaced
/// while it is read cannot give one revision the tags of one file and the
/// audio of another.
fn read_audio(
    root: &Path,
    rel: &str,
    payload: &mut Payload,
    colors: Option<&ScanColors>,
) -> Result<(), ReadError> {
    let mut hint = Hint::new();
    if let Some(extension) = Path::new(rel)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        hint.with_extension(extension);
    }
    let file = crate::walk::open_under(root, rel)
        .map_err(|error| failed(UNAVAILABLE, error.to_string()))?;
    let now = file.metadata().map_err(|error| io_failed(&error))?;
    let total = now.len();
    (payload.size, payload.mtime_ms) = (total, crate::walk::mtime_ms(&now));
    let file = Arc::new(file);
    let mut format = probe(Box::new(Bounded::of(&file, total)), &hint)?;
    payload.container = Some(format.format_info().short_name.to_owned());
    (payload.tags, payload.pictures) =
        ritornel_audio::metadata_with_visuals(format.as_mut(), &mut |hash, bytes| {
            if let Some(colors) = colors {
                colors.measure_if_unseen(hash, bytes);
            }
        });

    // The MPEG audio and FLAC readers scan for frames to the end of the
    // file, so a tag stored after the last frame is hidden from them.
    if matches!(
        format.format_info().short_name,
        "mp1" | "mp2" | "mp3" | "flac"
    ) {
        // Each reader keeps its own place, so this one may move the file's.
        let end = file
            .try_clone()
            .and_then(|mut file| audio_end(&mut file))
            .map_err(|error| io_failed(&error))?;
        if end < total {
            format = probe(Box::new(Bounded::of(&file, end)), &hint)?;
        }
    }

    let (audio, error) = ritornel_audio::read_packets(format.as_mut())?;
    payload.audio = Some(audio);
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Reads one file under a root and returns its payload. A file that cannot be
/// read as audio still has a payload, with the error in it; one read in part
/// has both the error and the hash of what was read. `size` and `mtime_ms` are
/// the walk's, and stand only if the file cannot be opened.
#[cfg(any(test, feature = "test-helpers"))]
pub fn read_file(
    root: &Path,
    rel_path: &str,
    size: u64,
    mtime_ms: i64,
    folder_images: Vec<FolderImage>,
) -> Payload {
    read_file_inner(root, rel_path, size, mtime_ms, folder_images, None)
}

/// Reads one file under a root and returns its payload, recording dominant
/// colours of unseen embedded pictures in `colors` keyed by hex BLAKE3 hash.
pub(crate) fn read_file_with_colors(
    root: &Path,
    rel_path: &str,
    size: u64,
    mtime_ms: i64,
    folder_images: Vec<FolderImage>,
    colors: &ScanColors,
) -> Payload {
    read_file_inner(root, rel_path, size, mtime_ms, folder_images, Some(colors))
}

fn read_file_inner(
    root: &Path,
    rel_path: &str,
    size: u64,
    mtime_ms: i64,
    folder_images: Vec<FolderImage>,
    colors: Option<&ScanColors>,
) -> Payload {
    let mut payload = Payload {
        v: PAYLOAD_VERSION,
        path: rel_path.to_owned(),
        size,
        mtime_ms,
        container: None,
        audio: None,
        tags: Vec::new(),
        pictures: Vec::new(),
        folder_images,
        error: None,
    };
    payload.error = caught(&mut payload, |payload| {
        read_audio(root, rel_path, payload, colors)
    })
    .err();
    if payload
        .error
        .as_ref()
        .is_some_and(|error| error.kind == UNAVAILABLE)
    {
        // What was read before the system said no is not the file's audio.
        payload.audio = None;
    }
    payload
}

/// Runs `read` on `payload`, and takes a panic in it, as a decoder may
/// have on a file it cannot make sense of, for a malformed file: the file is
/// recorded as unreadable, and the scan goes on to the next. What the read
/// had filled in is dropped.
fn caught(
    payload: &mut Payload,
    read: impl FnOnce(&mut Payload) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let panicked = match std::panic::catch_unwind(AssertUnwindSafe(|| read(payload))) {
        Ok(result) => return result,
        Err(panicked) => panicked,
    };
    let why = panicked
        .downcast_ref::<&str>()
        .map(|why| (*why).to_owned())
        .or_else(|| panicked.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no reason given".to_owned());
    payload.container = None;
    payload.audio = None;
    payload.tags.clear();
    payload.pictures.clear();
    Err(failed(
        "malformed",
        format!("the reader stopped on an error it did not expect: {why}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_that_panics_leaves_the_file_unreadable_and_nothing_half_read() {
        let mut payload = read_file(&crate::fixtures(), "a.flac", 0, 0, Vec::new());
        assert!(payload.audio.is_some() && payload.error.is_none());
        let panicked = caught(&mut payload, |_| panic!("an index out of bounds"));
        assert_eq!(
            panicked,
            Err(ReadError {
                kind: "malformed".to_owned(),
                message: "the reader stopped on an error it did not expect: an index out of bounds"
                    .to_owned(),
            })
        );
        assert!(payload.audio.is_none() && payload.tags.is_empty());
        assert_eq!(caught(&mut payload, |_| Ok(())), Ok(()));
        let malformed = failed("malformed", "no frames");
        assert_eq!(
            caught(&mut payload, |_| Err(malformed.clone())),
            Err(malformed)
        );
    }

    #[test]
    fn a_file_missing_at_read_time_is_unavailable() {
        // A file that is not there when it is read is unavailable, with
        // nothing of its audio kept.
        let payload = read_file(Path::new("/nonexistent-root"), "a.flac", 1, 1, Vec::new());
        assert_eq!(payload.error.unwrap().kind, UNAVAILABLE);
        assert_eq!(payload.audio, None);
    }

    #[test]
    fn a_folder_image_larger_than_the_cap_is_left_out_and_not_read_whole() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        std::fs::write(root.join("cover.png"), [7_u8; 16]).unwrap();
        let colors = ScanColors::new();
        let FolderImageRead::Read(kept) = folder_image(root, "cover.png", 5, 16, Some(&colors))
        else {
            panic!("at the cap, it is kept");
        };
        assert_eq!((kept.name.as_str(), kept.mtime_ms), ("cover.png", 5));
        assert_eq!(kept.picture.size, 16);
        assert_eq!(
            kept.picture.hash,
            blake3::hash(&[7; 16]).to_hex().to_string()
        );
        assert_eq!(
            folder_image(root, "cover.png", 5, 15, None),
            FolderImageRead::Absent
        );
        // The cap a scan reads with is the one embedded pictures have.
        assert!(matches!(
            read_folder_image(root, "cover.png", 5),
            FolderImageRead::Read(_)
        ));
        assert_eq!(
            read_folder_image(root, "missing.png", 5),
            FolderImageRead::Absent
        );
    }

    #[test]
    fn a_file_is_read_through_one_open_file_and_its_trailing_tags_kept_out_of_its_audio() {
        let fixtures = crate::fixtures();
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let flac = std::fs::read(fixtures.join("a.flac")).unwrap();
        std::fs::write(root.join("plain.flac"), &flac).unwrap();
        // An ID3v1 tag after the last frame, which a FLAC reader would
        // otherwise scan as frames.
        let mut tagged = flac.clone();
        let mut id3 = b"TAG".to_vec();
        id3.resize(128, b' ');
        tagged.extend(id3);
        std::fs::write(root.join("tagged.flac"), &tagged).unwrap();
        let plain = read_file(root, "plain.flac", 0, 0, Vec::new());
        let read = read_file(root, "tagged.flac", 0, 0, Vec::new());
        assert!(read.error.is_none(), "{:?}", read.error);
        // The audio is the same audio, read from the open file up to where
        // its tags begin, and the tags are that file's: its own, and the
        // one after its last frame.
        assert_eq!(read.audio, plain.audio);
        // So are the size and time, whatever the walk saw before.
        let now = std::fs::metadata(root.join("tagged.flac")).unwrap();
        assert_eq!(
            (read.size, read.mtime_ms),
            (now.len(), crate::walk::mtime_ms(&now))
        );
        let (trailing, own): (Vec<_>, Vec<_>) = read
            .tags
            .into_iter()
            .partition(|tag| tag.block.as_deref() == Some("id3v1"));
        assert_eq!(own, plain.tags);
        assert!(
            trailing.iter().any(|tag| tag.key == "GENRE"),
            "{trailing:?}"
        );
    }

    #[test]
    fn a_folders_own_image_is_known_by_its_name() {
        for name in [
            "cover.jpg",
            "Folder.JPG",
            "front.png",
            "COVER.jpeg",
            "cover.gif",
            "Folder.WebP",
            "front.BMP",
        ] {
            assert!(is_folder_image(name), "{name}");
        }
        for name in [
            "back.jpg",
            "cover.txt",
            "cover",
            "discover.jpg",
            "back.webp",
            "cover.tiff",
            "cover.jpg.bak",
        ] {
            assert!(!is_folder_image(name), "{name}");
        }
    }

    #[test]
    fn shared_embedded_picture_across_many_workers_decodes_once() {
        let fixtures = crate::fixtures();
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let flac = std::fs::read(fixtures.join("a.flac")).unwrap();
        let track_count = 48_usize;
        let workers = 16_usize;
        for i in 0..track_count {
            std::fs::write(root.join(format!("track-{i:02}.flac")), &flac).unwrap();
        }
        let shared_colors = ScanColors::new();
        let next = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(workers);
        let hashes: Mutex<Vec<String>> = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let (shared_colors, next, barrier, hashes) =
                    (&shared_colors, &next, &barrier, &hashes);
                scope.spawn(move || {
                    barrier.wait();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= track_count {
                            break;
                        }
                        let payload = read_file_with_colors(
                            root,
                            &format!("track-{i:02}.flac"),
                            0,
                            0,
                            Vec::new(),
                            shared_colors,
                        );
                        assert!(payload.error.is_none(), "{:?}", payload.error);
                        assert_eq!(payload.pictures.len(), 1);
                        hashes
                            .lock()
                            .unwrap()
                            .push(payload.pictures[0].hash.clone());
                    }
                });
            }
        });
        assert_eq!(shared_colors.decode_count(), 1);
        let hashes = hashes.into_inner().unwrap();
        assert_eq!(hashes.len(), track_count);
        let pic_hash = &hashes[0];
        assert!(hashes.iter().all(|h| h == pic_hash));
        assert!(
            shared_colors.get(pic_hash).is_some_and(|c| c.is_some()),
            "colour must be published before the batch joins"
        );
    }

    #[test]
    fn a_decoder_panic_while_measuring_color_keeps_track_intact() {
        let fixtures = crate::fixtures();
        let normal = read_file(&fixtures, "a.flac", 0, 0, Vec::new());
        assert!(normal.error.is_none(), "{:?}", normal.error);
        assert_eq!(normal.pictures.len(), 1);

        let colors = ScanColors::panicking();
        let first = read_file_with_colors(&fixtures, "a.flac", 0, 0, Vec::new(), &colors);
        assert!(first.error.is_none(), "{:?}", first.error);
        assert_eq!(first.audio, normal.audio);
        assert_eq!(first.tags, normal.tags);
        assert_eq!(first.pictures, normal.pictures);
        assert_eq!(colors.decode_count(), 1);
        assert_eq!(colors.get(&first.pictures[0].hash), Some(None));

        // A second track sharing that picture skips the panicking decode too.
        let second = read_file_with_colors(&fixtures, "a.flac", 0, 0, Vec::new(), &colors);
        assert!(second.error.is_none(), "{:?}", second.error);
        assert_eq!(second.audio, normal.audio);
        assert_eq!(colors.decode_count(), 1);
    }
}
