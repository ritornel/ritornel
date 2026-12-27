//! The ID3v2 tag that a WAV file holds in a RIFF chunk. Symphonia's reader
//! stops at the `data` chunk, and most taggers write theirs after it.

use std::io::{Error, ErrorKind, Read, SeekFrom};

use symphonia::core::io::{BufReader, MediaSource};
use symphonia::core::meta::MetadataRevision;
use symphonia::default::meta::embedded::riff::read_riff_id3_chunk;

/// The most chunks looked at. Real files have a dozen at most.
const MAX_CHUNKS: usize = 256;

/// The largest tag read, which is the largest picture kept. It is held in
/// memory whole.
const MAX_TAG_BYTES: u64 = crate::MAX_PICTURE_BYTES as u64;

/// The first ID3 chunk of a WAV file that has a tag or a picture, wherever in
/// the file it is. `None` for any other file, and where a chunk before it does
/// not end within the file. `source` must be seekable, and is left at any place.
pub(crate) fn id3(source: &mut dyn MediaSource) -> std::io::Result<Option<MetadataRevision>> {
    match find(source) {
        // The file is shorter than it was.
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        found => found,
    }
}

fn find(source: &mut dyn MediaSource) -> Result<Option<MetadataRevision>, Error> {
    let Some(total) = source.byte_len().filter(|total| *total >= 12) else {
        return Ok(None);
    };
    let mut header = [0; 12];
    source.seek(SeekFrom::Start(0))?;
    source.read_exact(&mut header)?;
    if !matches!(
        &header,
        [b'R', b'I', b'F', b'F', .., b'W', b'A', b'V', b'E']
    ) {
        return Ok(None);
    }
    let mut at = 12_u64;
    for _ in 0..MAX_CHUNKS {
        let Some(body) = at.checked_add(8).filter(|body| *body <= total) else {
            break;
        };
        let mut chunk = [0; 8];
        source.seek(SeekFrom::Start(at))?;
        source.read_exact(&mut chunk)?;
        let [id @ .., a, b, c, d] = chunk;
        let size = u64::from(u32::from_le_bytes([a, b, c, d]));
        if size > total - body {
            break;
        }
        if id.eq_ignore_ascii_case(b"ID3 ") && size <= MAX_TAG_BYTES {
            let mut tag = Vec::new();
            source.take(size).read_to_end(&mut tag)?;
            let read = read_riff_id3_chunk(&mut BufReader::new(&tag), &mut Vec::new());
            let read = read.ok().filter(|read| {
                let of_file = &read.media;
                !(of_file.tags.is_empty() && of_file.visuals.is_empty())
            });
            if read.is_some() {
                return Ok(read);
            }
        }
        // A chunk of an odd size is followed by a byte that its size leaves out.
        let Some(next) = body.checked_add(size + size % 2) else {
            break;
        };
        at = next;
    }
    Ok(None)
}
