//! Independent zstd frames for cold library evidence.

use std::io;

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, Error};

/// A frame must fit the largest supported lookup response, both when archived
/// and when read back. The bound also applies to untrusted frame headers.
const MAX_BYTES: usize = 16 * 1024 * 1024;

fn limited(length: usize) -> io::Result<usize> {
    if length > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cold payload exceeds 16 MiB",
        ));
    }
    Ok(length)
}

fn encode(bytes: &[u8]) -> io::Result<Vec<u8>> {
    limited(bytes.len())?;
    zstd::bulk::compress(bytes, 3)
}

fn decode(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let size = zstd::zstd_safe::get_frame_content_size(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid cold frame header"))?
        .unwrap_or(MAX_BYTES as u64);
    let size = usize::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cold frame size overflow"))?;
    zstd::bulk::decompress(bytes, limited(size)?)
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
            codec(value.as_bytes()?).map_err(|err| Error::UserFunctionError(Box::new(err)))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_frames_fail_before_allocation() {
        let bytes = vec![0; MAX_BYTES + 1];
        assert!(encode(&bytes).is_err());
        assert!(decode(&zstd::bulk::compress(&bytes, 3).unwrap()).is_err());
        assert!(decode(b"damaged").is_err());
        assert!(decode(&encode(b"").unwrap()).unwrap().is_empty());
    }
}
