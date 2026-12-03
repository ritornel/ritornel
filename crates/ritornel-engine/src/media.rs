//! Filesystem side of a scan. Tags and packets come from the same open file.
pub(crate) use ritornel_audio::{MAX_PICTURE_BYTES, UNAVAILABLE, audio_end, image_size, mime_of};
use ritornel_audio::{failed, io_failed, picture, probe};
use ritornel_domain::payload::{FolderImage, PAYLOAD_VERSION, Payload, ReadError};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use symphonia::core::{formats::probe::Hint, io::MediaSource};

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

/// A folder's own image, the file at `rel` under `root`, read whole to hash
/// it, as [`read_under`](crate::walk::read_under) reads it. One larger than
/// [`MAX_PICTURE_BYTES`] is left out, as a picture that large in a file is,
/// and no more of it than that is read.
pub(crate) fn read_folder_image(root: &Path, rel: &str, mtime_ms: i64) -> Option<FolderImage> {
    folder_image(root, rel, mtime_ms, MAX_PICTURE_BYTES)
}

/// [`read_folder_image`], with `cap` as the largest image kept.
fn folder_image(root: &Path, rel: &str, mtime_ms: i64, cap: usize) -> Option<FolderImage> {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let bytes = crate::walk::read_under(root, rel, cap as u64).ok()?;
    if bytes.len() > cap {
        return None;
    }
    Some(FolderImage {
        name: name.to_owned(),
        mtime_ms,
        picture: picture(&bytes, None, None, None),
    })
}

/// Reads the audio of the file at `rel` under `root` into `payload`: the
/// container, the tags, the pictures and the audio with its hash, under the
/// size and time the open file has. A file that cannot be opened, as [`open_under`](crate::walk::open_under) opens
/// it, is unavailable: it was not reached, so nothing is known of it. The
/// file is opened once, and the tags and the hash are both read from that
/// open file, so a file replaced while it is read cannot give one revision
/// the tags of one file and the audio of another.
fn read_audio(root: &Path, rel: &str, payload: &mut Payload) -> Result<(), ReadError> {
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
    (payload.tags, payload.pictures) = ritornel_audio::metadata(format.as_mut());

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

/// Reads one file under a root and returns its payload. A file that cannot
/// be read as audio still has a payload, with the error in it; one read in
/// part has both the error and the hash of what was read. `size` and
/// `mtime_ms` are the walk's, and stand only if the file cannot be opened.
pub(crate) fn read_file(
    root: &Path,
    rel_path: &str,
    size: u64,
    mtime_ms: i64,
    folder_images: Vec<FolderImage>,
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
    payload.error = caught(&mut payload, |payload| read_audio(root, rel_path, payload)).err();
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
        let mut payload = read_file(
            &crate::media_fixtures::fixtures(),
            "a.flac",
            0,
            0,
            Vec::new(),
        );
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
    fn the_size_of_an_image_is_read_from_its_header() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend([0, 0, 1, 0x2c, 0, 0, 0, 0xc8]);
        assert_eq!(image_size(&png), Some((300, 200)));
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc0, 0, 11, 8, 0, 0x40, 0, 0x80, 3,
        ];
        assert_eq!(image_size(&jpeg), Some((128, 64)));
        assert_eq!(image_size(b"GIF89a\x10\0\x08\0"), Some((16, 8)));
        // Lossy WebP, whose sides have a scale in their top two bits, and
        // extended WebP, whose sides are of 24 bits.
        let lossy = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\x10\0\0\x9d\x01\x2a\x2c\x41\xc8\x80";
        assert_eq!(image_size(lossy), Some((300, 200)));
        let extended = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x2b\x01\0\xc7\0\x01";
        assert_eq!(image_size(extended), Some((300, 65_736)));
        assert_eq!(image_size(b"RIFF\0\0\0\0WEBPOTHER"), None);
        // BMP: its oldest header, and one whose top row is first.
        let mut oldest = b"BM".to_vec();
        oldest.resize(14, 0);
        oldest.extend([12, 0, 0, 0, 0x2c, 1, 0xc8, 0]);
        assert_eq!(image_size(&oldest), Some((300, 200)));
        let mut top_first = b"BM".to_vec();
        top_first.resize(14, 0);
        for word in [40_i32, 300, -200] {
            top_first.extend(word.to_le_bytes());
        }
        assert_eq!(image_size(&top_first), Some((300, 200)));
        assert_eq!(image_size(b"not an image"), None);
        assert_eq!(image_size(&[0xff, 0xd8, 0xff]), None);
        for cut in [
            &lossy[..28],
            &extended[..29],
            &oldest[..20],
            &top_first[..24],
        ] {
            assert_eq!(image_size(cut), None);
        }
    }

    #[test]
    fn an_image_is_told_by_its_bytes_as_its_decoder_tells_it() {
        use image::ImageFormat;
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            #[cfg(feature = "extra-image-formats")]
            ImageFormat::Gif,
            #[cfg(feature = "extra-image-formats")]
            ImageFormat::WebP,
            #[cfg(feature = "extra-image-formats")]
            ImageFormat::Bmp,
        ] {
            let mut written = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(30, 20)
                .write_to(&mut written, format)
                .unwrap();
            let bytes = written.into_inner();
            assert_eq!(mime_of(&bytes), format.to_mime_type());
            assert_eq!(image_size(&bytes), Some((30, 20)), "{format:?}");
        }
        for other in [&b"not an image"[..], b"RIFF\0\0\0\0WAVE", b""] {
            assert_eq!(mime_of(other), "application/octet-stream");
        }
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
        let scratch = crate::testing::Scratch::new();
        let root = scratch.path();
        std::fs::write(root.join("cover.png"), [7_u8; 16]).unwrap();
        let kept = folder_image(root, "cover.png", 5, 16).expect("at the cap, it is kept");
        assert_eq!((kept.name.as_str(), kept.mtime_ms), ("cover.png", 5));
        assert_eq!(kept.picture.size, 16);
        assert_eq!(
            kept.picture.hash,
            blake3::hash(&[7; 16]).to_hex().to_string()
        );
        assert_eq!(folder_image(root, "cover.png", 5, 15), None);
        // The cap a scan reads with is the one embedded pictures have.
        assert!(read_folder_image(root, "cover.png", 5).is_some());
    }

    #[test]
    fn a_file_is_read_through_one_open_file_and_its_trailing_tags_kept_out_of_its_audio() {
        let fixtures = crate::media_fixtures::fixtures();
        let scratch = crate::testing::Scratch::new();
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
}
