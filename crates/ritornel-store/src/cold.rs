//! Independent zstd frames for cold library evidence.

use std::io::{self, Read};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Error};

/// A frame must fit the largest supported lookup response, both when archived
/// and when read back. The bound also applies to untrusted frame headers.
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;

fn check_length(length: u64) -> io::Result<()> {
    if length > MAX_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cold payload exceeds 16 MiB",
        ));
    }
    Ok(())
}

pub(crate) fn encode(bytes: &[u8]) -> io::Result<Vec<u8>> {
    check_length(bytes.len() as u64)?;
    zstd::bulk::compress(bytes, 3)
}

/// What was in a frame. It errs when that is not one whole frame, or holds more
/// than is kept in any.
pub fn decode(bytes: &[u8]) -> io::Result<Vec<u8>> {
    use zstd::zstd_safe::{find_frame_compressed_size, get_frame_content_size};

    let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
    if !bytes.starts_with(&0xFD2FB528u32.to_le_bytes())
        || find_frame_compressed_size(bytes) != Ok(bytes.len())
    {
        return Err(invalid("expected one complete zstd frame"));
    }
    if let Ok(Some(size)) = get_frame_content_size(bytes) {
        check_length(size)?;
    }
    let mut out = Vec::new();
    let mut decoder = zstd::stream::read::Decoder::with_buffer(bytes)?;
    decoder.window_log_max(24)?;
    decoder
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    check_length(out.len() as u64)?;
    Ok(out)
}

/// Install the archive functions on a store or import connection. Both take
/// bytes and return bytes. Readers of text evidence explicitly cast to TEXT.
pub fn register(connection: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_DIRECTONLY;
    for (name, codec) in [
        ("zstd_compress", encode as fn(&[u8]) -> _),
        ("zstd_decompress", decode),
    ] {
        connection.create_scalar_function(name, 1, flags, move |ctx| {
            let value = ctx.get_raw(0);
            if value == ValueRef::Null {
                return Ok(Value::Null);
            }
            codec(value.as_bytes()?)
                .map(Value::Blob)
                .map_err(|err| Error::UserFunctionError(Box::new(err)))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(bytes: &[u8]) {
        assert_eq!(
            decode(bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn maximum_payload_round_trips() {
        let bytes = vec![1; MAX_BYTES];
        assert_eq!(decode(&encode(&bytes).unwrap()).unwrap(), bytes);
    }

    #[test]
    fn oversized_payload_fails_to_encode() {
        assert_eq!(
            encode(&vec![0; MAX_BYTES + 1]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn large_window_frame_fails_to_decode() {
        // A one-byte raw block with a 128 MiB window.
        rejected(&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x88, 0x09, 0x00, 0x00, 0x78]);
    }

    #[test]
    fn oversized_declared_length_fails_to_decode() {
        rejected(&zstd::bulk::compress(&vec![0; MAX_BYTES + 1], 3).unwrap());
    }

    fn unknown_size(bytes: &[u8]) -> Vec<u8> {
        let frame = zstd::stream::encode_all(bytes, 3).unwrap();
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&frame).unwrap(),
            None
        );
        frame
    }

    #[test]
    fn unknown_size_frame_round_trips() {
        let bytes = vec![1; MAX_BYTES];
        assert_eq!(decode(&unknown_size(&bytes)).unwrap(), bytes);
    }

    #[test]
    fn oversized_unknown_size_frame_fails_to_decode() {
        rejected(&unknown_size(&vec![0; MAX_BYTES + 1]));
    }

    #[test]
    fn false_declared_length_fails_to_decode() {
        // Single-segment frame, four-byte content size, final empty raw block.
        let frame = [0x28, 0xb5, 0x2f, 0xfd, 0xa0, 0, 0, 0, 1, 1, 0, 0];
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&frame).unwrap(),
            Some(MAX_BYTES as u64)
        );
        rejected(&frame);
    }

    #[test]
    fn concatenated_frames_fail_to_decode() {
        let frame = encode(b"data").unwrap();
        rejected(&[&frame[..], &frame].concat());
    }

    #[test]
    fn trailing_empty_frame_fails_to_decode() {
        rejected(&[encode(b"data").unwrap(), encode(b"").unwrap()].concat());
    }

    const SKIPPABLE: [u8; 8] = [0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];

    #[test]
    fn skippable_frame_fails_to_decode() {
        rejected(&SKIPPABLE);
    }

    #[test]
    fn trailing_skippable_frame_fails_to_decode() {
        rejected(&[encode(b"data").unwrap().as_slice(), &SKIPPABLE].concat());
    }

    #[test]
    fn trailing_bytes_fail_to_decode() {
        rejected(&[encode(b"data").unwrap().as_slice(), b"x"].concat());
    }

    #[test]
    fn empty_input_requires_a_frame() {
        rejected(b"");
        assert!(decode(&encode(b"").unwrap()).unwrap().is_empty());
    }

    #[test]
    fn sql_null_propagates() {
        let db = Connection::open_in_memory().unwrap();
        register(&db).unwrap();
        let nulls: bool = db
            .query_row(
                "SELECT zstd_compress(NULL) IS NULL AND zstd_decompress(NULL) IS NULL",
                [],
                crate::sql_row::scalar,
            )
            .unwrap();
        assert!(nulls);
    }
}
