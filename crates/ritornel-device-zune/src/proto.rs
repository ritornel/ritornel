//! MTP/PTP wire codec and narrow transport abstraction for Zune devices.
//!
//! All PTP/MTP wire framing and `mtp-rs` calls are isolated behind
//! [`PtpTransport`] so [`crate::session::ZuneSession`] can be tested completely
//! offline against an in-memory responder as well as live over USB.

use std::fmt;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::channel::{mpsc, oneshot};
use futures::executor::block_on;
use futures::future::{Either, select};
use futures::{Stream, StreamExt};
use mtp_rs::UsbSpeed;
use mtp_rs::mtp::{DeviceWatchBuilder, MtpDeviceInfo};
use mtp_rs::ptp::{
    DevicePropertyCode, ObjectFormatCode, ObjectHandle, ObjectInfo, ObjectPropertyCode,
    OperationCode, PropertyDataType, PropertyValue, PtpDevice, PtpError, PtpSession, ResponseCode,
    StorageId,
};
use ritornel_device::{DeviceError, Digest, MtpEndpoint, Progress, Result};

/// MTP/PTP operation codes used by Zune sessions.
pub(crate) const OP_GET_OBJECT_PROP_LIST: u16 = 0x9805;
pub(crate) const OP_SET_OBJECT_PROP_LIST: u16 = 0x9806;
pub(crate) const OP_SEND_OBJECT_PROP_LIST: u16 = 0x9808;
pub(crate) const OP_GET_OBJECT_REFERENCES: u16 = 0x9810;
pub(crate) const OP_SET_OBJECT_REFERENCES: u16 = 0x9811;
pub(crate) const OP_SEND_WMDRMPD_APP_REQUEST: u16 = 0x9212;
pub(crate) const OP_GET_WMDRMPD_APP_RESPONSE: u16 = 0x9213;
pub(crate) const OP_ENABLE_TRUSTED_FILES_OPS: u16 = 0x9214;
pub(crate) const OP_END_TRUSTED_APP_SESSION: u16 = 0x9216;

/// MTP response codes.
pub(crate) const RESP_OK: u16 = 0x2001;
pub(crate) const RESP_OPERATION_NOT_SUPPORTED: u16 = 0x2005;
pub(crate) const RESP_PARAMETER_NOT_SUPPORTED: u16 = 0x2006;
pub(crate) const RESP_INVALID_OBJECT_HANDLE: u16 = 0x2009;
pub(crate) const RESP_INVALID_OBJECT_FORMAT_CODE: u16 = 0x200b;
pub(crate) const RESP_STORE_FULL: u16 = 0x200c;
pub(crate) const RESP_OBJECT_TOO_LARGE: u16 = 0x200d;
pub(crate) const RESP_ACCESS_DENIED: u16 = 0x200f;
pub(crate) const RESP_DEVICE_BUSY: u16 = 0x2019;
pub(crate) const RESP_INVALID_OBJECT_PROP_CODE: u16 = 0xa801;
pub(crate) const RESP_OBJECT_PROP_NOT_SUPPORTED: u16 = 0xa80a;

/// Rejects PTP reserved sentinel handles (`0x0000_0000` root/none and
/// `0xFFFF_FFFF` all-objects selector) before any object mutation or delete.
pub(crate) fn validate_object_handle(handle: u32) -> Result<u32> {
    if handle == 0 || handle == u32::MAX {
        return Err(bad_data("device returned reserved PTP object handle"));
    }
    Ok(handle)
}

/// MTP object format codes.
pub(crate) const FMT_UNDEFINED: u16 = 0x3000;
pub(crate) const FMT_MP3: u16 = 0x3009;
pub(crate) const FMT_ABSTRACT_ARTIST: u16 = 0xb218;
pub(crate) const FMT_ABSTRACT_AUDIO_ALBUM: u16 = 0xba03;
pub(crate) const FMT_JPEG: u16 = 0x3801;

/// MTP device property codes.
pub(crate) const DEV_PROP_FRIENDLY_NAME: u16 = 0xd402;
pub(crate) const DEV_PROP_SESSION_INITIATOR: u16 = 0xd406;

/// MTP object property codes.
pub(crate) const PROP_OBJECT_SIZE: u16 = 0xdc04;
pub(crate) const PROP_OBJECT_FILE_NAME: u16 = 0xdc07;
pub(crate) const PROP_PUOID: u16 = 0xdc41;
pub(crate) const PROP_NAME: u16 = 0xdc44;
pub(crate) const PROP_ARTIST: u16 = 0xdc46;
pub(crate) const PROP_SAMPLE_FORMAT: u16 = 0xdc81;
pub(crate) const PROP_SAMPLE_DATA: u16 = 0xdc86;
pub(crate) const PROP_DURATION: u16 = 0xdc89;
pub(crate) const PROP_RATING: u16 = 0xdc8a;
pub(crate) const PROP_TRACK: u16 = 0xdc8b;
pub(crate) const PROP_GENRE: u16 = 0xdc8c;
pub(crate) const PROP_USE_COUNT: u16 = 0xdc91;
pub(crate) const PROP_META_GENRE: u16 = 0xdc95;
/// Zune-specific 128-bit GUID property used to stamp Ritornel ownership on
/// `0xBA03` album objects and Zune HD `0xB218` artist objects (`0` on unmanaged
/// objects).
pub(crate) const PROP_ZUNE_OWNERSHIP_TOKEN: u16 = 0xda97;
/// Zune HD 32-bit handle reference linking audio, video, and `0xBA03` album
/// objects to a `0xB218` (`AbstractArtist`) object.
pub(crate) const PROP_ZUNE_ARTIST_ID: u16 = 0xdab9;

/// MTP datatype codes.
pub(crate) const TYPE_INT8: u16 = 0x0001;
pub(crate) const TYPE_UINT8: u16 = 0x0002;
pub(crate) const TYPE_INT16: u16 = 0x0003;
pub(crate) const TYPE_UINT16: u16 = 0x0004;
pub(crate) const TYPE_INT32: u16 = 0x0005;
pub(crate) const TYPE_UINT32: u16 = 0x0006;
pub(crate) const TYPE_INT64: u16 = 0x0007;
pub(crate) const TYPE_UINT64: u16 = 0x0008;
pub(crate) const TYPE_INT128: u16 = 0x0009;
pub(crate) const TYPE_UINT128: u16 = 0x000a;
pub(crate) const TYPE_STR: u16 = 0xffff;

/// Chunk size for streamed USB uploads (a multiple of the 512-byte USB 2.0
/// high-speed bulk max packet size).
pub(crate) const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

/// Default per-operation USB timeout.
const USB_TIMEOUT: Duration = Duration::from_secs(30);

/// Device identity read from PTP `GetDeviceInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PtpDeviceInfo {
    pub(crate) manufacturer: String,
    pub(crate) model: String,
    pub(crate) device_version: String,
    pub(crate) serial_number: String,
    /// True when `GetDeviceInfo::playback_formats` advertises `0xB218`
    /// (`AbstractArtist`), as on Zune HD firmware, where track/album artist
    /// strings are derived from `0xDAB9` (`ArtistId`) handles rather than
    /// string `0xDC46` writes.
    pub(crate) supports_abstract_artist: bool,
    /// Object format codes advertised by `GetDeviceInfo::playback_formats`.
    pub(crate) playback_formats: Vec<u16>,
}

/// Storage capacity read from PTP `GetStorageInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PtpStorageInfo {
    pub(crate) max_capacity: u64,
    pub(crate) free_space_bytes: u64,
    pub(crate) description: String,
    pub(crate) volume_identifier: String,
}

/// Basic metadata read from PTP `GetObjectInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PtpObjectInfo {
    pub(crate) format: u16,
    pub(crate) size: u64,
    pub(crate) parent: u32,
    pub(crate) filename: String,
}

/// One decoded property entry from `GetObjectPropList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PropEntry {
    pub(crate) handle: u32,
    pub(crate) prop: u16,
    pub(crate) value: PropValue,
}

/// Typed value inside an MTP `ObjectPropList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PropValue {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    Str(String),
    Bytes(Vec<u8>),
}

/// Verifies that `reader` is at EOF by probing a single byte, retrying
/// `Interrupted` and honouring `progress.cancelled()`.
pub(crate) fn probe_eof(reader: &mut dyn Read, progress: &dyn Progress) -> Result<()> {
    let mut extra = [0u8; 1];
    loop {
        if progress.cancelled() {
            return Err(DeviceError::Cancelled);
        }
        match reader.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(DeviceError::DigestMismatch),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DeviceError::Io(err)),
        }
    }
}

/// `Send + Unpin` chunk stream fed on demand from the calling thread so
/// synchronous [`Read`] sources stream directly to USB in O(1) memory while
/// checking live cancellation whenever the transport requests a chunk.
pub(crate) struct UploadStream {
    rx: mpsc::Receiver<std::result::Result<Bytes, io::Error>>,
    sent: Arc<AtomicU64>,
    want_chunk: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
}

impl Stream for UploadStream {
    type Item = std::result::Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.cancelled.load(Ordering::Relaxed) {
            if self.aborted.swap(true, Ordering::Relaxed) {
                return Poll::Ready(None);
            }
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "upload cancelled",
            ))));
        }
        match Pin::new(&mut self.rx).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.sent.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Pending => {
                self.want_chunk.store(true, Ordering::Relaxed);
                Poll::Pending
            }
            other => other,
        }
    }
}

fn abort_io_error(err: &DeviceError) -> io::Error {
    let kind = match err {
        DeviceError::Cancelled => io::ErrorKind::Interrupted,
        DeviceError::DigestMismatch => io::ErrorKind::InvalidData,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, "upload stream aborted")
}

fn read_next_verified_chunk(
    reader: &mut dyn Read,
    buf: &mut [u8],
    hasher: &mut blake3::Hasher,
    total: &mut u64,
    expected_bytes: u64,
    expected_digest: Digest,
    progress: &dyn Progress,
) -> Result<(Bytes, bool)> {
    let want = buf
        .len()
        .min(usize::try_from(expected_bytes - *total).unwrap_or(usize::MAX));
    let mut filled = 0usize;
    while filled < want {
        if progress.cancelled() {
            return Err(DeviceError::Cancelled);
        }
        let Some(tail) = buf.get_mut(filled..want) else {
            break;
        };
        match reader.read(tail) {
            Ok(0) => return Err(DeviceError::DigestMismatch),
            Ok(n) if n <= tail.len() => filled += n,
            Ok(_) => return Err(bad_data("upload reader exceeded requested buffer length")),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DeviceError::Io(err)),
        }
    }
    let slice = buf.get(..filled).unwrap_or_default();
    *total = total.saturating_add(filled as u64);
    hasher.update(slice);
    let is_last = *total == expected_bytes;
    if is_last {
        probe_eof(reader, progress)?;
        if Digest(*hasher.finalize().as_bytes()) != expected_digest {
            return Err(DeviceError::DigestMismatch);
        }
    }
    Ok((Bytes::copy_from_slice(slice), is_last))
}

/// Streams `reader` into an async MTP `SendObject` future in fixed-size chunks
/// (`UPLOAD_CHUNK_BYTES`) with O(1) memory overhead, verifying exact byte length
/// and BLAKE3 digest before releasing the final chunk.
pub(crate) fn drive_upload_stream<F, E>(
    reader: &mut dyn Read,
    expected_bytes: u64,
    expected_digest: Digest,
    progress: &dyn Progress,
    start: impl FnOnce(UploadStream) -> F,
    map_err: impl FnOnce(E) -> DeviceError,
) -> Result<()>
where
    F: std::future::Future<Output = std::result::Result<(), E>>,
{
    if expected_bytes == 0 {
        probe_eof(reader, progress)?;
        if Digest(*blake3::hash(&[]).as_bytes()) != expected_digest {
            return Err(DeviceError::DigestMismatch);
        }
    }

    let (tx, rx) = mpsc::channel(0);
    let sent = Arc::new(AtomicU64::new(0));
    let want_chunk = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(progress.cancelled()));
    let aborted = Arc::new(AtomicBool::new(false));
    let stream = UploadStream {
        rx,
        sent: Arc::clone(&sent),
        want_chunk: Arc::clone(&want_chunk),
        cancelled: Arc::clone(&cancelled),
        aborted: Arc::clone(&aborted),
    };
    let mut fut = std::pin::pin!(start(stream));
    let mut tx = (expected_bytes > 0).then_some(tx);
    let chunk_cap =
        UPLOAD_CHUNK_BYTES.min(usize::try_from(expected_bytes).unwrap_or(UPLOAD_CHUNK_BYTES));
    let mut buf = vec![0u8; chunk_cap];
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    let mut digest_verified = expected_bytes == 0;
    let mut stream_error: Option<DeviceError> = None;
    let mut last_reported: u64 = 0;

    let report_progress = |last: &mut u64| {
        let now = sent.load(Ordering::Relaxed);
        if now > *last {
            *last = now;
            progress.written(now);
        }
    };

    let result = block_on(futures::future::poll_fn(|cx| {
        loop {
            if progress.cancelled() {
                cancelled.store(true, Ordering::Relaxed);
            }
            if let Poll::Ready(res) = fut.as_mut().poll(cx) {
                report_progress(&mut last_reported);
                return Poll::Ready(res);
            }
            report_progress(&mut last_reported);

            let Some(sender) = tx.as_mut() else {
                return Poll::Pending;
            };
            if !want_chunk.swap(false, Ordering::Relaxed) {
                return Poll::Pending;
            }
            match sender.poll_ready(cx) {
                Poll::Pending => {
                    want_chunk.store(true, Ordering::Relaxed);
                    return Poll::Pending;
                }
                Poll::Ready(Err(_)) => {
                    tx = None;
                    continue;
                }
                Poll::Ready(Ok(())) => {}
            }

            match read_next_verified_chunk(
                reader,
                &mut buf,
                &mut hasher,
                &mut total,
                expected_bytes,
                expected_digest,
                progress,
            ) {
                Ok((chunk, is_last)) => {
                    let _ = sender.start_send(Ok(chunk));
                    if is_last {
                        digest_verified = true;
                        tx = None;
                    }
                }
                Err(err) => {
                    let _ = sender.start_send(Err(abort_io_error(&err)));
                    stream_error = Some(err);
                    tx = None;
                }
            }
        }
    }));

    match result {
        Ok(()) => {
            if let Some(err) = stream_error {
                return Err(err);
            }
            if aborted.load(Ordering::Relaxed) {
                return Err(DeviceError::Cancelled);
            }
            if !digest_verified || sent.load(Ordering::Relaxed) != expected_bytes {
                return Err(DeviceError::DigestMismatch);
            }
            if expected_bytes == 0 {
                progress.written(0);
            }
            Ok(())
        }
        Err(err) => {
            let mapped = map_err(err);
            if matches!(mapped, DeviceError::Detached) {
                return Err(DeviceError::Detached);
            }
            if let Some(source_err) = stream_error {
                return Err(source_err);
            }
            if aborted.load(Ordering::Relaxed) {
                return Err(DeviceError::Cancelled);
            }
            Err(mapped)
        }
    }
}

/// Narrow synchronous PTP/MTP transport implemented by [`MtpRsTransport`] (live
/// USB) and the in-memory test responder (offline tests).
pub(crate) trait PtpTransport: Send {
    fn get_device_info(&mut self) -> Result<PtpDeviceInfo>;
    fn get_device_prop_string(&mut self, prop: u16) -> Result<Option<String>>;
    fn set_device_prop_string(&mut self, prop: u16, value: &str) -> Result<()>;
    fn get_storage_ids(&mut self) -> Result<Vec<u32>>;
    fn get_storage_info(&mut self, storage: u32) -> Result<PtpStorageInfo>;
    fn get_object_handles(
        &mut self,
        storage: u32,
        format: Option<u16>,
        parent: Option<u32>,
    ) -> Result<Vec<u32>>;
    fn get_object_info(&mut self, handle: u32) -> Result<PtpObjectInfo>;
    fn get_object(&mut self, handle: u32) -> Result<Vec<u8>>;
    fn get_partial_object(&mut self, handle: u32, offset: u32, max_bytes: u32) -> Result<Vec<u8>>;
    fn send_object_info(
        &mut self,
        storage: u32,
        parent: u32,
        format: u16,
        size: u32,
        filename: &str,
    ) -> Result<u32>;
    fn send_object_bytes(&mut self, data: &[u8]) -> Result<()>;
    fn send_object_stream(
        &mut self,
        reader: &mut dyn Read,
        expected_bytes: u64,
        expected_digest: Digest,
        progress: &dyn Progress,
    ) -> Result<()>;
    fn delete_object(&mut self, handle: u32) -> Result<()>;
    fn set_object_prop_value(&mut self, handle: u32, prop: u16, data: &[u8]) -> Result<()>;
    fn get_object_prop_value(&mut self, handle: u32, prop: u16) -> Result<Vec<u8>>;
    fn execute(&mut self, op: u16, params: &[u32]) -> Result<(u16, Vec<u32>)>;
    fn execute_with_send(
        &mut self,
        op: u16,
        params: &[u32],
        data: &[u8],
    ) -> Result<(u16, Vec<u32>)>;
    fn execute_with_receive(&mut self, op: u16, params: &[u32])
    -> Result<(u16, Vec<u32>, Vec<u8>)>;
    fn close(&mut self) -> Result<()>;
}

/// Builder for MTP `ObjectPropList` payloads (`0x9806` / `0x9808`).
#[derive(Debug)]
pub(crate) struct PropListBuilder {
    count: u32,
    buf: Vec<u8>,
}

impl PropListBuilder {
    pub(crate) fn new() -> Self {
        Self {
            count: 0,
            buf: vec![0, 0, 0, 0],
        }
    }

    fn push_header(&mut self, handle: u32, prop: u16, datatype: u16) {
        self.count = self.count.saturating_add(1);
        self.buf.extend_from_slice(&handle.to_le_bytes());
        self.buf.extend_from_slice(&prop.to_le_bytes());
        self.buf.extend_from_slice(&datatype.to_le_bytes());
    }

    pub(crate) fn push_u16(&mut self, handle: u32, prop: u16, val: u16) {
        self.push_header(handle, prop, TYPE_UINT16);
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn push_u32(&mut self, handle: u32, prop: u16, val: u32) {
        self.push_header(handle, prop, TYPE_UINT32);
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn push_u128(&mut self, handle: u32, prop: u16, val: u128) {
        self.push_header(handle, prop, TYPE_UINT128);
        self.buf.extend_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn push_str(&mut self, handle: u32, prop: u16, value: &str) {
        self.push_header(handle, prop, TYPE_STR);
        encode_mtp_string(value, &mut self.buf);
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        if let Some(slot) = self.buf.get_mut(..4) {
            slot.copy_from_slice(&self.count.to_le_bytes());
        }
        self.buf
    }
}

/// Encodes `value` as an MTP length-prefixed UTF-16LE string, truncating at
/// most 254 UTF-16 code units without splitting surrogate pairs.
pub(crate) fn encode_mtp_string(value: &str, out: &mut Vec<u8>) {
    if value.is_empty() {
        out.push(0);
        return;
    }
    let mut units: Vec<u16> = Vec::new();
    for ch in value.chars() {
        let mut pair = [0u16; 2];
        let encoded = ch.encode_utf16(&mut pair);
        if units.len() + encoded.len() > 254 {
            break;
        }
        units.extend_from_slice(encoded);
    }
    let count = u8::try_from(units.len() + 1).unwrap_or(255);
    out.push(count);
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

/// Sanitises an album or artist name into a safe `<stem><suffix>` MTP filename
/// that never contains path/FAT-invalid characters and never loses its suffix
/// under MTP's 254 UTF-16 code unit limit.
fn sanitize_zune_filename(name: &str, suffix: &str, fallback_stem: &str) -> String {
    let max_stem_units = 254usize.saturating_sub(suffix.len());
    let mut stem = String::new();
    let mut units = 0usize;
    for ch in name.chars() {
        let safe = if ch.is_control()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            '_'
        } else {
            ch
        };
        let need = safe.len_utf16();
        if units + need > max_stem_units {
            break;
        }
        stem.push(safe);
        units += need;
    }
    let trimmed = stem.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        format!("{fallback_stem}{suffix}")
    } else {
        format!("{trimmed}{suffix}")
    }
}

pub(crate) fn sanitize_album_filename(name: &str) -> String {
    sanitize_zune_filename(name, ".alb", "Album")
}

pub(crate) fn sanitize_artist_filename(name: &str) -> String {
    sanitize_zune_filename(name, ".art", "Artist")
}

/// Encodes a `UINT32` array (`0x9811` `SetObjectReferences`).
pub(crate) fn encode_u32_array(items: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + items.len() * 4);
    let len = u32::try_from(items.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    for item in items {
        out.extend_from_slice(&item.to_le_bytes());
    }
    out
}

/// Parses a `UINT32` array (`0x9810` `GetObjectReferences`).
///
/// Rejects empty buffers so a truncated response cannot silently masquerade as
/// an empty reference list (an empty MTP `AUINT32` carries a 4-byte zero count).
pub(crate) fn parse_u32_array(data: &[u8]) -> Result<Vec<u32>> {
    let count_bytes: [u8; 4] = data
        .get(..4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| bad_data("truncated u32 array header"))?;
    let count = u32::from_le_bytes(count_bytes) as usize;
    let body = data
        .get(4..)
        .ok_or_else(|| bad_data("truncated u32 array body"))?;
    if body.len() < count.saturating_mul(4) {
        return Err(bad_data("u32 array shorter than declared count"));
    }
    let mut out = Vec::with_capacity(count);
    for chunk in body.as_chunks::<4>().0.iter().take(count) {
        out.push(u32::from_le_bytes(*chunk));
    }
    Ok(out)
}

/// Encodes an `AUINT8` array (`0xDC86` `RepresentativeSampleData`).
pub(crate) fn encode_auint8(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + bytes.len());
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Parses an `AUINT8` array (`0xDC86` `RepresentativeSampleData`).
pub(crate) fn parse_auint8(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let len_bytes: [u8; 4] = data
        .get(..4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| bad_data("truncated AUINT8 header"))?;
    let len = u32::from_le_bytes(len_bytes) as usize;
    let payload = data
        .get(4..4usize.saturating_add(len))
        .ok_or_else(|| bad_data("AUINT8 payload shorter than declared length"))?;
    Ok(payload.to_vec())
}

/// Parses a little-endian 16-bit property (`Rating` `0xDC8A`) from `GetObjectPropValue`.
pub(crate) fn parse_u16_prop(data: &[u8]) -> Result<u16> {
    let bytes: [u8; 2] = data
        .try_into()
        .map_err(|_| bad_data("expected 2-byte UINT16 property value"))?;
    Ok(u16::from_le_bytes(bytes))
}

/// Parses a little-endian 32-bit property (such as `UseCount` `0xDC91` or
/// `ArtistId` `0xDAB9`) from `GetObjectPropValue`.
pub(crate) fn parse_u32_prop(data: &[u8]) -> Result<u32> {
    let bytes: [u8; 4] = data
        .try_into()
        .map_err(|_| bad_data("expected 4-byte UINT32 property value"))?;
    Ok(u32::from_le_bytes(bytes))
}

/// Parses a little-endian 128-bit `PUOID` (`0xDC41`) from `GetObjectPropValue`.
pub(crate) fn parse_u128_prop(data: &[u8]) -> Result<u128> {
    let bytes: [u8; 16] = data
        .try_into()
        .map_err(|_| bad_data("expected 16-byte UINT128 property value"))?;
    Ok(u128::from_le_bytes(bytes))
}

/// Parses an MTP `ObjectPropList` response (`0x9805`).
pub(crate) fn parse_prop_list(data: &[u8]) -> Result<Vec<PropEntry>> {
    if data.len() < 4 {
        return Err(bad_data("ObjectPropList shorter than 4 bytes"));
    }
    let mut cur = Cursor::new(data);
    let count = cur.read_u32()? as usize;
    let mut entries = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let handle = cur.read_u32()?;
        let prop = cur.read_u16()?;
        let datatype = cur.read_u16()?;
        let value = match datatype {
            TYPE_INT8 | TYPE_UINT8 => PropValue::U8(cur.read_u8()?),
            TYPE_INT16 | TYPE_UINT16 => PropValue::U16(cur.read_u16()?),
            TYPE_INT32 | TYPE_UINT32 => PropValue::U32(cur.read_u32()?),
            TYPE_INT64 | TYPE_UINT64 => PropValue::U64(cur.read_u64()?),
            TYPE_INT128 | TYPE_UINT128 => PropValue::U128(cur.read_u128()?),
            TYPE_STR => PropValue::Str(cur.read_mtp_string()?),
            dt if (0x4001..=0x400a).contains(&dt) => {
                let elem_len: usize = match dt {
                    0x4001 | 0x4002 => 1,
                    0x4003 | 0x4004 => 2,
                    0x4005 | 0x4006 => 4,
                    0x4007 | 0x4008 => 8,
                    0x4009 | 0x400a => 16,
                    _ => return Err(bad_data("unsupported MTP array datatype")),
                };
                let elems = cur.read_u32()? as usize;
                let byte_len = elems
                    .checked_mul(elem_len)
                    .ok_or_else(|| bad_data("MTP array length overflow"))?;
                PropValue::Bytes(cur.read_bytes(byte_len)?.to_vec())
            }
            _ => return Err(bad_data("unsupported MTP datatype in ObjectPropList")),
        };
        entries.push(PropEntry {
            handle,
            prop,
            value,
        });
    }
    Ok(entries)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| bad_data("cursor overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| bad_data("unexpected end of MTP payload"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = self.read_bytes(1)?;
        b.first().copied().ok_or_else(|| bad_data("missing u8"))
    }

    fn read_u16(&mut self) -> Result<u16> {
        let b: [u8; 2] = self
            .read_bytes(2)?
            .try_into()
            .map_err(|_| bad_data("missing u16"))?;
        Ok(u16::from_le_bytes(b))
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b: [u8; 4] = self
            .read_bytes(4)?
            .try_into()
            .map_err(|_| bad_data("missing u32"))?;
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let b: [u8; 8] = self
            .read_bytes(8)?
            .try_into()
            .map_err(|_| bad_data("missing u64"))?;
        Ok(u64::from_le_bytes(b))
    }

    fn read_u128(&mut self) -> Result<u128> {
        let b: [u8; 16] = self
            .read_bytes(16)?
            .try_into()
            .map_err(|_| bad_data("missing u128"))?;
        Ok(u128::from_le_bytes(b))
    }

    fn read_mtp_string(&mut self) -> Result<String> {
        let count = usize::from(self.read_u8()?);
        if count == 0 {
            return Ok(String::new());
        }
        let raw = self.read_bytes(count * 2)?;
        let mut units = Vec::with_capacity(count);
        for pair in raw.as_chunks::<2>().0 {
            units.push(u16::from_le_bytes(*pair));
        }
        if units.last() == Some(&0) {
            units.pop();
        }
        Ok(String::from_utf16_lossy(&units))
    }
}

fn bad_data(message: &str) -> DeviceError {
    DeviceError::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

/// Live USB transport backed by `mtp-rs`.
pub(crate) struct MtpRsTransport {
    session: Option<PtpSession>,
}

impl fmt::Debug for MtpRsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtpRsTransport").finish_non_exhaustive()
    }
}

impl MtpRsTransport {
    pub(crate) fn open(endpoint: &MtpEndpoint, known_usb_ids: &[(u16, u16)]) -> Result<Self> {
        // Verify the device at this USB port still matches the discovered
        // VID/PID and USB descriptor serial before opening it.
        let matching = PtpDevice::list_devices_with_known(known_usb_ids)
            .map_err(crate::platform::map_open_error)?
            .into_iter()
            .find(|dev| dev.location_id == endpoint.location_id);
        let Some(dev) = matching else {
            return Err(DeviceError::Detached);
        };
        if dev.vendor_id != endpoint.vendor_id
            || dev.product_id != endpoint.product_id
            || (endpoint.serial.is_some() && dev.serial_number != endpoint.serial)
        {
            return Err(DeviceError::Detached);
        }

        // Open by USB serial when available so a quick port swap between check
        // and open cannot bind to a different player on the same port.
        let builder = PtpDevice::builder()
            .known_devices(known_usb_ids)
            .timeout(USB_TIMEOUT);
        let ptp = match endpoint.serial.as_deref() {
            Some(serial) => block_on(builder.open_by_serial(serial)),
            None => block_on(builder.open_by_location(endpoint.location_id)),
        }
        .map_err(crate::platform::map_open_error)?;
        let session = block_on(ptp.open_session()).map_err(map_ptp_error)?;
        session.set_split_header_data(true);

        Ok(Self {
            session: Some(session),
        })
    }

    fn session(&self) -> Result<&PtpSession> {
        self.session.as_ref().ok_or(DeviceError::Detached)
    }
}

pub(crate) fn map_ptp_error(error: PtpError) -> DeviceError {
    match error {
        PtpError::Protocol {
            code: ResponseCode::InvalidObjectHandle,
            ..
        } => DeviceError::NotFound,
        PtpError::Protocol {
            code: ResponseCode::StoreFull | ResponseCode::ObjectTooLarge,
            ..
        } => DeviceError::NoSpace,
        PtpError::Protocol {
            code: ResponseCode::DeviceBusy,
            ..
        } => DeviceError::Busy,
        PtpError::Protocol { code, .. }
            if matches!(
                u16::from(code),
                RESP_OPERATION_NOT_SUPPORTED
                    | RESP_PARAMETER_NOT_SUPPORTED
                    | RESP_INVALID_OBJECT_FORMAT_CODE
                    | RESP_INVALID_OBJECT_PROP_CODE
                    | RESP_OBJECT_PROP_NOT_SUPPORTED
            ) =>
        {
            DeviceError::Unsupported
        }
        other => map_neutral_error(mtp_rs::Error::from(other)),
    }
}

pub(crate) fn map_neutral_error(error: mtp_rs::Error) -> DeviceError {
    match error {
        mtp_rs::Error::Disconnected | mtp_rs::Error::NoDevice | mtp_rs::Error::DeviceReset => {
            DeviceError::Detached
        }
        mtp_rs::Error::NotFound | mtp_rs::Error::StaleHandle => DeviceError::NotFound,
        mtp_rs::Error::StorageFull => DeviceError::NoSpace,
        mtp_rs::Error::Busy | mtp_rs::Error::ExclusiveAccess => DeviceError::Busy,
        mtp_rs::Error::Cancelled => DeviceError::Cancelled,
        mtp_rs::Error::Unsupported => DeviceError::Unsupported,
        other => DeviceError::Io(io::Error::other(other.to_string())),
    }
}

impl PtpTransport for MtpRsTransport {
    fn get_device_info(&mut self) -> Result<PtpDeviceInfo> {
        let info = block_on(self.session()?.get_device_info()).map_err(map_ptp_error)?;
        let mut playback_formats: Vec<u16> = info
            .playback_formats
            .iter()
            .map(|&fmt| u16::from(fmt))
            .collect();
        playback_formats.sort_unstable();
        playback_formats.dedup();
        let supports_abstract_artist = playback_formats.contains(&FMT_ABSTRACT_ARTIST);
        Ok(PtpDeviceInfo {
            manufacturer: info.manufacturer,
            model: info.model,
            device_version: info.device_version,
            serial_number: info.serial_number,
            supports_abstract_artist,
            playback_formats,
        })
    }

    fn get_device_prop_string(&mut self, prop: u16) -> Result<Option<String>> {
        match block_on(
            self.session()?.get_device_prop_value_typed(
                DevicePropertyCode::from(prop),
                PropertyDataType::String,
            ),
        ) {
            Ok(PropertyValue::String(s)) => Ok(Some(s)),
            Ok(_) => Ok(None),
            Err(PtpError::Protocol {
                code: ResponseCode::DevicePropNotSupported,
                ..
            }) => Ok(None),
            Err(err) => Err(map_ptp_error(err)),
        }
    }

    fn set_device_prop_string(&mut self, prop: u16, value: &str) -> Result<()> {
        block_on(self.session()?.set_device_prop_value_typed(
            DevicePropertyCode::from(prop),
            &PropertyValue::String(value.to_owned()),
        ))
        .map_err(map_ptp_error)
    }

    fn get_storage_ids(&mut self) -> Result<Vec<u32>> {
        let ids = block_on(self.session()?.get_storage_ids()).map_err(map_ptp_error)?;
        Ok(ids.into_iter().map(|id| id.0).collect())
    }

    fn get_storage_info(&mut self, storage: u32) -> Result<PtpStorageInfo> {
        let info = block_on(self.session()?.get_storage_info(StorageId(storage)))
            .map_err(map_ptp_error)?;
        Ok(PtpStorageInfo {
            max_capacity: info.max_capacity,
            free_space_bytes: info.free_space_bytes,
            description: info.description,
            volume_identifier: info.volume_identifier,
        })
    }

    fn get_object_handles(
        &mut self,
        storage: u32,
        format: Option<u16>,
        parent: Option<u32>,
    ) -> Result<Vec<u32>> {
        let handles = block_on(self.session()?.get_object_handles(
            StorageId(storage),
            format.map(ObjectFormatCode::from),
            parent.map(ObjectHandle),
        ))
        .map_err(map_ptp_error)?;
        Ok(handles.into_iter().map(|h| h.0).collect())
    }

    fn get_object_info(&mut self, handle: u32) -> Result<PtpObjectInfo> {
        let info = block_on(self.session()?.get_object_info(ObjectHandle(handle)))
            .map_err(map_ptp_error)?;
        Ok(PtpObjectInfo {
            format: u16::from(info.format),
            size: info.size,
            parent: info.parent.0,
            filename: info.filename,
        })
    }

    fn get_object(&mut self, handle: u32) -> Result<Vec<u8>> {
        block_on(self.session()?.get_object(ObjectHandle(handle))).map_err(map_ptp_error)
    }

    fn get_partial_object(&mut self, handle: u32, offset: u32, max_bytes: u32) -> Result<Vec<u8>> {
        block_on(self.session()?.get_partial_object(
            ObjectHandle(handle),
            u64::from(offset),
            max_bytes,
        ))
        .map_err(map_ptp_error)
    }

    fn send_object_info(
        &mut self,
        storage: u32,
        parent: u32,
        format: u16,
        size: u32,
        filename: &str,
    ) -> Result<u32> {
        let mut info = ObjectInfo::default();
        info.storage_id = StorageId(storage);
        info.format = ObjectFormatCode::from(format);
        info.size = u64::from(size);
        info.parent = ObjectHandle(parent);
        info.filename = filename.to_owned();
        let (_, _, handle) = block_on(self.session()?.send_object_info(
            StorageId(storage),
            ObjectHandle(parent),
            &info,
        ))
        .map_err(map_ptp_error)?;
        Ok(handle.0)
    }

    fn send_object_bytes(&mut self, data: &[u8]) -> Result<()> {
        block_on(self.session()?.send_object(data)).map_err(map_ptp_error)
    }

    fn send_object_stream(
        &mut self,
        reader: &mut dyn Read,
        expected_bytes: u64,
        expected_digest: Digest,
        progress: &dyn Progress,
    ) -> Result<()> {
        let session = self.session()?;
        drive_upload_stream(
            reader,
            expected_bytes,
            expected_digest,
            progress,
            |stream| session.send_object_stream(expected_bytes, stream),
            map_ptp_error,
        )
    }

    fn delete_object(&mut self, handle: u32) -> Result<()> {
        let handle = validate_object_handle(handle)?;
        block_on(self.session()?.delete_object(ObjectHandle(handle))).map_err(map_ptp_error)
    }

    fn set_object_prop_value(&mut self, handle: u32, prop: u16, data: &[u8]) -> Result<()> {
        let session = self.session()?;
        let object = ObjectHandle(handle);
        let code = ObjectPropertyCode::from(prop);
        if prop == PROP_SAMPLE_DATA {
            retry_transient_write(&COVER_RETRY_BACKOFFS, std::thread::sleep, || {
                block_on(session.set_object_prop_value(object, code, data))
            })
        } else {
            block_on(session.set_object_prop_value(object, code, data)).map_err(map_ptp_error)
        }
    }

    fn get_object_prop_value(&mut self, handle: u32, prop: u16) -> Result<Vec<u8>> {
        block_on(
            self.session()?
                .get_object_prop_value(ObjectHandle(handle), ObjectPropertyCode::from(prop)),
        )
        .map_err(map_ptp_error)
    }

    fn execute(&mut self, op: u16, params: &[u32]) -> Result<(u16, Vec<u32>)> {
        let resp = block_on(self.session()?.execute(OperationCode::from(op), params))
            .map_err(map_ptp_error)?;
        Ok((u16::from(resp.code), resp.params))
    }

    fn execute_with_send(
        &mut self,
        op: u16,
        params: &[u32],
        data: &[u8],
    ) -> Result<(u16, Vec<u32>)> {
        let resp = block_on(self.session()?.execute_with_send(
            OperationCode::from(op),
            params,
            data,
        ))
        .map_err(map_ptp_error)?;
        Ok((u16::from(resp.code), resp.params))
    }

    fn execute_with_receive(
        &mut self,
        op: u16,
        params: &[u32],
    ) -> Result<(u16, Vec<u32>, Vec<u8>)> {
        let (resp, data) = block_on(
            self.session()?
                .execute_with_receive(OperationCode::from(op), params),
        )
        .map_err(map_ptp_error)?;
        Ok((u16::from(resp.code), resp.params, data))
    }

    fn close(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            block_on(session.close()).map_err(map_ptp_error)?;
        }
        Ok(())
    }
}

/// Backoff schedule for retrying transient `SetObjectPropValue(0xDC86)`
/// `GeneralError` / `DeviceBusy` responses on Zune HD firmware (`04.05`),
/// which can reject a cover update on a `0xBA03` album right after an earlier
/// write to that album while its background artwork cache flushes.
const COVER_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(75),
    Duration::from_millis(150),
    Duration::from_millis(300),
];

fn retry_transient_write<F, S>(backoffs: &[Duration], mut sleep: S, mut write: F) -> Result<()>
where
    F: FnMut() -> std::result::Result<(), PtpError>,
    S: FnMut(Duration),
{
    let mut attempt = 0usize;
    loop {
        match write() {
            Ok(()) => return Ok(()),
            Err(
                err @ PtpError::Protocol {
                    code: ResponseCode::GeneralError | ResponseCode::DeviceBusy,
                    ..
                },
            ) => {
                if let Some(&delay) = backoffs.get(attempt) {
                    attempt += 1;
                    sleep(delay);
                    continue;
                }
                return Err(map_ptp_error(err));
            }
            Err(err) => return Err(map_ptp_error(err)),
        }
    }
}

/// Converts a raw MTP response code returned by `execute*` into `Result<()>`.
pub(crate) fn check_response(code: u16, context: &str) -> Result<()> {
    match code {
        RESP_OK => Ok(()),
        RESP_INVALID_OBJECT_HANDLE => Err(DeviceError::NotFound),
        RESP_STORE_FULL | RESP_OBJECT_TOO_LARGE => Err(DeviceError::NoSpace),
        RESP_DEVICE_BUSY => Err(DeviceError::Busy),
        RESP_OPERATION_NOT_SUPPORTED
        | RESP_PARAMETER_NOT_SUPPORTED
        | RESP_INVALID_OBJECT_FORMAT_CODE
        | RESP_INVALID_OBJECT_PROP_CODE
        | RESP_OBJECT_PROP_NOT_SUPPORTED => Err(DeviceError::Unsupported),
        RESP_ACCESS_DENIED => Err(DeviceError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{context}: MTP AccessDenied (0x{code:04x})"),
        ))),
        other => Err(DeviceError::Io(io::Error::other(format!(
            "{context}: MTP response 0x{other:04x}"
        )))),
    }
}

fn endpoint_from_info(info: MtpDeviceInfo) -> MtpEndpoint {
    let speed = info.speed.and_then(|speed| {
        match speed {
            UsbSpeed::Low => Some("low"),
            UsbSpeed::Full => Some("full"),
            UsbSpeed::High => Some("high"),
            UsbSpeed::Super | UsbSpeed::SuperPlus => Some("super"),
            _ => None,
        }
        .map(str::to_owned)
    });
    MtpEndpoint {
        vendor_id: info.vendor_id,
        product_id: info.product_id,
        serial: info.serial_number,
        location_id: info.location_id,
        vendor: info.manufacturer,
        product: info.product,
        speed,
    }
}

/// Lists attached USB MTP endpoints matching standard MTP descriptors or
/// `known_usb_ids` (note: descriptor probing for unclassified devices follows
/// `mtp-rs`'s discovery rules).
pub fn list_mtp_endpoints(known_usb_ids: &[(u16, u16)]) -> Result<Vec<MtpEndpoint>> {
    let devices = PtpDevice::list_devices_with_known(known_usb_ids).map_err(map_ptp_error)?;
    Ok(devices.into_iter().map(endpoint_from_info).collect())
}

struct WatchGuard {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// Watches USB hotplug events for MTP endpoints (including `known_usb_ids`) and
/// invokes `wake` whenever one arrives or leaves, until the returned guard is
/// dropped.
///
/// `wake` runs outside the async executor so it may safely open sessions or
/// acquire locks. Do not drop the returned guard while holding a lock that
/// `wake` waits on. Returns `None` if USB hotplug notifications are unavailable.
pub fn watch_mtp_endpoints(
    known_usb_ids: &[(u16, u16)],
    wake: Box<dyn Fn() + Send + Sync>,
) -> Option<Box<dyn Send>> {
    let mut watch = DeviceWatchBuilder::new()
        .known_devices(known_usb_ids)
        .watch()
        .ok()?;
    let (tx, mut rx) = oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("ritornel-mtp-watch".to_owned())
        .spawn(move || {
            loop {
                let got_event = block_on(async {
                    let next_event = std::pin::pin!(watch.next());
                    matches!(
                        select(next_event, &mut rx).await,
                        Either::Left((Some(_), _))
                    )
                });
                if !got_event {
                    break;
                }
                // Run `wake` outside `block_on` so callers cannot hit a nested
                // executor panic if they invoke synchronous MTP calls.
                wake();
            }
        })
        .ok()?;
    Some(Box::new(WatchGuard {
        stop: Some(tx),
        thread: Some(thread),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prop_list_round_trips_strings_integers_and_u128() {
        let mut builder = PropListBuilder::new();
        builder.push_u16(0x10, PROP_TRACK, 7);
        builder.push_u32(0x10, PROP_USE_COUNT, 42);
        builder.push_u128(0x10, PROP_PUOID, 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        builder.push_str(0x10, PROP_NAME, "Paper Kites ♫");
        builder.push_str(0x10, PROP_GENRE, "");
        let encoded = builder.finish();

        let parsed = parse_prop_list(&encoded).unwrap();
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0].value, PropValue::U16(7));
        assert_eq!(parsed[1].value, PropValue::U32(42));
        assert_eq!(
            parsed[2].value,
            PropValue::U128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210)
        );
        assert_eq!(parsed[3].value, PropValue::Str("Paper Kites ♫".to_owned()));
        assert_eq!(parsed[4].value, PropValue::Str(String::new()));
    }

    #[test]
    fn long_mtp_string_truncates_cleanly_at_surrogate_boundary() {
        // 253 BMP chars + one 2-unit emoji (total 255 > 254): emoji must not be split.
        let mut s = "a".repeat(253);
        s.push('🎵');
        let mut out = Vec::new();
        encode_mtp_string(&s, &mut out);
        assert_eq!(out[0], 254); // 253 units + NUL
        assert_eq!(out.len(), 1 + 254 * 2);
    }

    #[test]
    fn u32_and_auint8_arrays_round_trip_and_reject_truncation() {
        let refs = encode_u32_array(&[10, 20, 30]);
        assert_eq!(parse_u32_array(&refs).unwrap(), vec![10, 20, 30]);
        assert_eq!(
            parse_u32_array(&encode_u32_array(&[])).unwrap(),
            Vec::<u32>::new()
        );
        // Empty buffer lacks the 4-byte count header and must be rejected.
        assert!(parse_u32_array(&[]).is_err());
        assert!(parse_u32_array(&refs[..6]).is_err());

        let jpg = encode_auint8(&[0xff, 0xd8, 0xff, 0xd9]);
        assert_eq!(parse_auint8(&jpg).unwrap(), vec![0xff, 0xd8, 0xff, 0xd9]);
        assert_eq!(parse_auint8(&encode_auint8(&[])).unwrap(), Vec::<u8>::new());
        assert!(parse_auint8(&jpg[..5]).is_err());
    }

    #[test]
    fn reserved_handles_response_codes_and_album_filenames_are_validated() {
        assert!(validate_object_handle(0).is_err());
        assert!(validate_object_handle(u32::MAX).is_err());
        assert_eq!(validate_object_handle(1).unwrap(), 1);

        assert!(check_response(RESP_OK, "op").is_ok());
        assert!(matches!(
            check_response(RESP_INVALID_OBJECT_HANDLE, "op"),
            Err(DeviceError::NotFound)
        ));
        assert!(matches!(
            check_response(RESP_STORE_FULL, "op"),
            Err(DeviceError::NoSpace)
        ));
        assert!(matches!(
            check_response(RESP_OBJECT_TOO_LARGE, "op"),
            Err(DeviceError::NoSpace)
        ));
        assert!(matches!(
            check_response(RESP_DEVICE_BUSY, "op"),
            Err(DeviceError::Busy)
        ));
        assert!(matches!(
            check_response(RESP_OPERATION_NOT_SUPPORTED, "op"),
            Err(DeviceError::Unsupported)
        ));
        assert!(matches!(
            check_response(RESP_PARAMETER_NOT_SUPPORTED, "op"),
            Err(DeviceError::Unsupported)
        ));
        assert!(matches!(
            check_response(RESP_ACCESS_DENIED, "op"),
            Err(DeviceError::Io(ref err)) if err.kind() == io::ErrorKind::PermissionDenied
        ));

        assert_eq!(sanitize_album_filename("AC/DC: Live?"), "AC_DC_ Live_.alb");
        assert_eq!(sanitize_album_filename("..."), "Album.alb");
        let long = "a".repeat(300);
        let sanitized = sanitize_album_filename(&long);
        assert!(sanitized.ends_with(".alb"));
        assert!(sanitized.encode_utf16().count() <= 254);
    }

    #[test]
    fn cover_prop_write_retries_only_transient_errors() {
        let backoffs = [
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(40),
        ];

        // Recovers from transient GeneralError and DeviceBusy.
        let mut sleeps = Vec::new();
        let mut attempts = 0usize;
        retry_transient_write(
            &backoffs,
            |d| sleeps.push(d),
            || {
                attempts += 1;
                match attempts {
                    1 => Err(PtpError::Protocol {
                        code: ResponseCode::GeneralError,
                        operation: OperationCode::SetObjectPropValue,
                    }),
                    2 => Err(PtpError::Protocol {
                        code: ResponseCode::DeviceBusy,
                        operation: OperationCode::SetObjectPropValue,
                    }),
                    _ => Ok(()),
                }
            },
        )
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(10), Duration::from_millis(20)]
        );

        // Exhausting retries preserves the final mapped error.
        let mut sleeps = Vec::new();
        let mut attempts = 0usize;
        let err = retry_transient_write(
            &backoffs,
            |d| sleeps.push(d),
            || {
                attempts += 1;
                Err(PtpError::Protocol {
                    code: ResponseCode::GeneralError,
                    operation: OperationCode::SetObjectPropValue,
                })
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 4);
        assert_eq!(sleeps, backoffs);
        assert!(matches!(err, DeviceError::Io(_)));

        // Non-transient errors fail immediately without retrying.
        let mut sleeps = Vec::new();
        let mut attempts = 0usize;
        let err = retry_transient_write(
            &backoffs,
            |d| sleeps.push(d),
            || {
                attempts += 1;
                Err(PtpError::Protocol {
                    code: ResponseCode::StoreFull,
                    operation: OperationCode::SetObjectPropValue,
                })
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(sleeps.is_empty());
        assert!(matches!(err, DeviceError::NoSpace));
    }

    struct RecordingProgress {
        cancel_after: Option<u64>,
        cancel_now: Arc<AtomicBool>,
        written: std::sync::Mutex<Vec<u64>>,
        latest: AtomicU64,
    }

    impl RecordingProgress {
        fn new(cancel_after: Option<u64>) -> Self {
            Self {
                cancel_after,
                cancel_now: Arc::new(AtomicBool::new(false)),
                written: std::sync::Mutex::new(Vec::new()),
                latest: AtomicU64::new(0),
            }
        }

        fn with_flag(cancel_now: Arc<AtomicBool>) -> Self {
            Self {
                cancel_after: None,
                cancel_now,
                written: std::sync::Mutex::new(Vec::new()),
                latest: AtomicU64::new(0),
            }
        }

        fn recorded(&self) -> Vec<u64> {
            self.written.lock().unwrap().clone()
        }
    }

    impl Progress for RecordingProgress {
        fn cancelled(&self) -> bool {
            self.cancel_now.load(Ordering::Relaxed)
                || self
                    .cancel_after
                    .is_some_and(|limit| self.latest.load(Ordering::Relaxed) >= limit)
        }

        fn written(&self, bytes: u64) {
            self.latest.store(bytes, Ordering::Relaxed);
            self.written.lock().unwrap().push(bytes);
        }
    }

    /// Yields `Poll::Pending` for `remaining` polls while self-waking so tests
    /// can hold the sink busy without threads or sleeps and assert backpressure
    /// or mid-transfer cancellation.
    async fn pause_sink(mut remaining: usize, mut on_poll: impl FnMut(usize)) {
        futures::future::poll_fn(|cx| {
            on_poll(remaining);
            if remaining == 0 {
                Poll::Ready(())
            } else {
                remaining -= 1;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }

    struct CountingReader<'a> {
        data: &'a [u8],
        pos: usize,
        read_bytes: Arc<AtomicU64>,
        fail_at: Option<(usize, io::ErrorKind)>,
        interrupt_once_at: Option<usize>,
    }

    impl Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(at) = self.interrupt_once_at
                && self.pos >= at
            {
                self.interrupt_once_at = None;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "retry me"));
            }
            if let Some((at, kind)) = self.fail_at
                && self.pos >= at
            {
                return Err(io::Error::new(kind, "injected source read failure"));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            self.read_bytes.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
    }

    #[test]
    fn drive_upload_stream_bounds_read_ahead_to_one_chunk() {
        let payload: Vec<u8> = (0..(UPLOAD_CHUNK_BYTES * 4 + 1234))
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let digest = Digest(*blake3::hash(&payload).as_bytes());
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut reader = CountingReader {
            data: &payload,
            pos: 0,
            read_bytes: Arc::clone(&read_bytes),
            fail_at: None,
            interrupt_once_at: Some(UPLOAD_CHUNK_BYTES + 17),
        };
        let progress = RecordingProgress::new(None);
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let max_lead = Arc::new(AtomicU64::new(0));

        let received_sink = Arc::clone(&received);
        let read_sink = Arc::clone(&read_bytes);
        let lead_sink = Arc::clone(&max_lead);
        drive_upload_stream(
            &mut reader,
            payload.len() as u64,
            digest,
            &progress,
            move |mut stream| async move {
                let mut consumed = 0u64;
                // Hold the sink busy across several polls before touching the
                // stream: an unbounded channel would drain the entire reader here.
                pause_sink(5, |_| {
                    let lead = read_sink.load(Ordering::Relaxed).saturating_sub(consumed);
                    lead_sink.fetch_max(lead, Ordering::Relaxed);
                })
                .await;
                assert_eq!(
                    read_sink.load(Ordering::Relaxed),
                    0,
                    "producer must not read ahead before sink requests a chunk"
                );
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(DeviceError::Io)?;
                    consumed += chunk.len() as u64;
                    pause_sink(3, |_| {
                        let lead = read_sink.load(Ordering::Relaxed).saturating_sub(consumed);
                        lead_sink.fetch_max(lead, Ordering::Relaxed);
                    })
                    .await;
                    assert_eq!(read_sink.load(Ordering::Relaxed), consumed);
                    received_sink.lock().unwrap().extend_from_slice(&chunk);
                }
                Ok::<(), DeviceError>(())
            },
            |err| err,
        )
        .unwrap();

        assert_eq!(*received.lock().unwrap(), payload);
        assert!(
            max_lead.load(Ordering::Relaxed) <= UPLOAD_CHUNK_BYTES as u64,
            "stream must never read more than one chunk ahead of sink"
        );
        let written = progress.recorded();
        assert!(!written.is_empty());
        assert!(written.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(written.last().copied(), Some(payload.len() as u64));
    }

    #[test]
    fn drive_upload_stream_cancels_queued_final_chunk() {
        let payload = vec![0x6du8; UPLOAD_CHUNK_BYTES + 1024];
        let expected_len = payload.len() as u64;
        let digest = Digest(*blake3::hash(&payload).as_bytes());
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut reader = CountingReader {
            data: &payload,
            pos: 0,
            read_bytes: Arc::clone(&read_bytes),
            fail_at: None,
            interrupt_once_at: None,
        };
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let progress = RecordingProgress::with_flag(Arc::clone(&cancel_flag));
        let received = Arc::new(AtomicU64::new(0));

        let read_sink = Arc::clone(&read_bytes);
        let cancel_sink = Arc::clone(&cancel_flag);
        let received_sink = Arc::clone(&received);
        let err = drive_upload_stream(
            &mut reader,
            expected_len,
            digest,
            &progress,
            move |mut stream| async move {
                let first = stream.next().await.unwrap().map_err(DeviceError::Io)?;
                received_sink.fetch_add(first.len() as u64, Ordering::Relaxed);
                // Cancel on pause_sink's final poll, immediately before polling
                // stream.next().await in the very same transport poll: demand-driven
                // chunk production must observe live cancellation before reading or
                // yielding the final chunk.
                pause_sink(3, |remaining| {
                    assert_eq!(read_sink.load(Ordering::Relaxed), UPLOAD_CHUNK_BYTES as u64);
                    if remaining == 0 {
                        cancel_sink.store(true, Ordering::Relaxed);
                    }
                })
                .await;
                while let Some(item) = stream.next().await {
                    let chunk = item.map_err(DeviceError::Io)?;
                    received_sink.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                Ok::<(), DeviceError>(())
            },
            |err| err,
        )
        .unwrap_err();

        assert!(matches!(err, DeviceError::Cancelled));
        assert_eq!(received.load(Ordering::Relaxed), UPLOAD_CHUNK_BYTES as u64);
        assert_eq!(
            read_bytes.load(Ordering::Relaxed),
            UPLOAD_CHUNK_BYTES as u64
        );
    }

    #[test]
    fn drive_upload_stream_aborts_on_source_or_sink_faults() {
        let base = vec![0x42u8; UPLOAD_CHUNK_BYTES * 2 + 512];
        let digest = Digest(*blake3::hash(&base).as_bytes());
        let drain = |mut stream: UploadStream, received: Arc<AtomicU64>| async move {
            while let Some(item) = stream.next().await {
                let chunk = item.map_err(DeviceError::Io)?;
                received.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            Ok::<(), DeviceError>(())
        };

        // 1. Short read stops before delivering full length.
        let short = &base[..base.len() - 10];
        let got = Arc::new(AtomicU64::new(0));
        let err = drive_upload_stream(
            &mut io::Cursor::new(short),
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |s| drain(s, Arc::clone(&got)),
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
        assert!(got.load(Ordering::Relaxed) < base.len() as u64);

        // 2. Trailing byte past expected_bytes withholds the final chunk.
        let mut long = base.clone();
        long.push(0x99);
        let got = Arc::new(AtomicU64::new(0));
        let err = drive_upload_stream(
            &mut io::Cursor::new(&long),
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |s| drain(s, Arc::clone(&got)),
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
        assert_eq!(got.load(Ordering::Relaxed), (UPLOAD_CHUNK_BYTES * 2) as u64);

        // 3. Digest mismatch on final byte withholds the final chunk.
        let mut flipped = base.clone();
        *flipped.last_mut().unwrap() ^= 0xff;
        let got = Arc::new(AtomicU64::new(0));
        let err = drive_upload_stream(
            &mut io::Cursor::new(&flipped),
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |s| drain(s, Arc::clone(&got)),
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
        assert_eq!(got.load(Ordering::Relaxed), (UPLOAD_CHUNK_BYTES * 2) as u64);

        // 4. Mid-stream source I/O error preserves its exact ErrorKind.
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut failing = CountingReader {
            data: &base,
            pos: 0,
            read_bytes: Arc::clone(&read_bytes),
            fail_at: Some((UPLOAD_CHUNK_BYTES, io::ErrorKind::BrokenPipe)),
            interrupt_once_at: None,
        };
        let got = Arc::new(AtomicU64::new(0));
        let err = drive_upload_stream(
            &mut failing,
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |s| drain(s, Arc::clone(&got)),
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DeviceError::Io(ref io_err) if io_err.kind() == io::ErrorKind::BrokenPipe
        ));

        // 5. Mid-stream cancellation stops reading after the first chunk.
        let read_bytes = Arc::new(AtomicU64::new(0));
        let mut reader = CountingReader {
            data: &base,
            pos: 0,
            read_bytes: Arc::clone(&read_bytes),
            fail_at: None,
            interrupt_once_at: None,
        };
        let got = Arc::new(AtomicU64::new(0));
        let err = drive_upload_stream(
            &mut reader,
            base.len() as u64,
            digest,
            &RecordingProgress::new(Some(UPLOAD_CHUNK_BYTES as u64)),
            |s| drain(s, Arc::clone(&got)),
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::Cancelled));
        assert_eq!(
            read_bytes.load(Ordering::Relaxed),
            UPLOAD_CHUNK_BYTES as u64
        );

        // 6. Transport Detached takes precedence over stream abort error.
        let err = drive_upload_stream(
            &mut io::Cursor::new(&flipped),
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |mut stream| async move {
                while let Some(item) = stream.next().await {
                    if item.is_err() {
                        return Err(DeviceError::Detached);
                    }
                }
                Ok(())
            },
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::Detached));

        // 7. Premature Ok(()) from a transport that ignores the stream fails defensively.
        let err = drive_upload_stream(
            &mut io::Cursor::new(&base),
            base.len() as u64,
            digest,
            &RecordingProgress::new(None),
            |_stream| async { Ok::<(), DeviceError>(()) },
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
    }

    #[test]
    fn drive_upload_stream_validates_zero_byte_uploads() {
        let empty_digest = Digest(*blake3::hash(&[]).as_bytes());
        let progress = RecordingProgress::new(None);
        let started = Arc::new(AtomicU64::new(0));
        let started_ok = Arc::clone(&started);
        drive_upload_stream(
            &mut io::Cursor::new(&[]),
            0,
            empty_digest,
            &progress,
            move |mut stream| async move {
                started_ok.fetch_add(1, Ordering::Relaxed);
                assert!(stream.next().await.is_none());
                Ok::<(), DeviceError>(())
            },
            |err| err,
        )
        .unwrap();
        assert_eq!(started.load(Ordering::Relaxed), 1);
        assert_eq!(progress.recorded(), vec![0]);

        // Trailing byte when expected_bytes == 0 fails before invoking the sink.
        let started = Arc::new(AtomicU64::new(0));
        let started_extra = Arc::clone(&started);
        let err = drive_upload_stream(
            &mut io::Cursor::new(b"x"),
            0,
            empty_digest,
            &RecordingProgress::new(None),
            move |_stream| async move {
                started_extra.fetch_add(1, Ordering::Relaxed);
                Ok::<(), DeviceError>(())
            },
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
        assert_eq!(started.load(Ordering::Relaxed), 0);

        // Wrong digest when expected_bytes == 0 fails before invoking the sink.
        let bad_digest = Digest(*blake3::hash(b"non-empty").as_bytes());
        let started_bad = Arc::clone(&started);
        let err = drive_upload_stream(
            &mut io::Cursor::new(&[]),
            0,
            bad_digest,
            &RecordingProgress::new(None),
            move |_stream| async move {
                started_bad.fetch_add(1, Ordering::Relaxed);
                Ok::<(), DeviceError>(())
            },
            |err| err,
        )
        .unwrap_err();
        assert!(matches!(err, DeviceError::DigestMismatch));
        assert_eq!(started.load(Ordering::Relaxed), 0);
    }
}
