//! Link-session downloads. Only decoded digests enter the cache lookup.

use super::*;
#[cfg(feature = "transcode")]
use ritornel_transcode::Codec;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub(super) async fn cached(
    State(core): State<Arc<Core>>,
    auth: Authenticated,
    Path(key): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if auth.peer().is_none() || !auth.has(&Permission::LibraryRead) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(key) = hex::decode_array::<32>(&key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    serve_cached(&core, key, method, headers).await
}

#[cfg(not(feature = "transcode"))]
async fn serve_cached(
    _core: &Arc<Core>,
    _key: [u8; 32],
    _method: Method,
    _headers: HeaderMap,
) -> Response {
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

#[cfg(feature = "transcode")]
async fn serve_cached(
    core: &Arc<Core>,
    key: [u8; 32],
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some(service) = core.transcodes() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let transfer = match service.pool.transfer(key.into()).await {
        Ok(Some(transfer)) => transfer,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            warn!(%error,"cache lookup failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let entry = transfer.entry();
    let size = entry.size_bytes;
    let mime = match entry.codec() {
        Codec::Mp3 => "audio/mpeg",
        Codec::Opus => "audio/ogg",
        Codec::Flac => "audio/flac",
    };
    let etag = format!("\"{}\"", entry.file_hash);
    let response = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::CONTENT_TYPE, mime);
    let path = entry.path().to_owned();
    ranged(response, size, Some(&etag), method, &headers, async move {
        Ok((tokio::fs::File::open(path).await?, transfer))
    })
    .await
}

/// Open the file only for GET. Keep its cache pin, if any, until the last chunk.
pub(super) async fn ranged<P: Send + 'static>(
    response: axum::http::response::Builder,
    size: u64,
    etag: Option<&str>,
    method: Method,
    headers: &HeaderMap,
    open: impl Future<Output = std::io::Result<(tokio::fs::File, P)>>,
) -> Response {
    let mut response = response.header(header::ACCEPT_RANGES, "bytes");
    let (start, len) = if let Some(raw) = headers.get(header::RANGE)
        && headers
            .get(header::IF_RANGE)
            .is_none_or(|validator| Some(validator.as_bytes()) == etag.map(str::as_bytes))
    {
        let range = raw.to_str().ok().and_then(|value| byte_range(value, size));
        let Some((start, end)) =
            range.filter(|_| headers.get_all(header::RANGE).iter().count() == 1)
        else {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        };
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
        (start, end - start + 1)
    } else {
        (0, size)
    };
    let body = if method == Method::HEAD {
        axum::body::Body::empty()
    } else {
        let (mut file, transfer) = match open.await {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return StatusCode::NOT_FOUND.into_response();
            }
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let chunks = futures_util::stream::try_unfold(
            (file, len, transfer),
            |(mut file, left, pin)| async move {
                if left == 0 {
                    return Ok(None);
                }
                let mut chunk = vec![0; left.min(AUDIO_CHUNK as u64) as usize];
                let n = file.read(&mut chunk).await?;
                if n == 0 {
                    return Err(std::io::Error::from(ErrorKind::UnexpectedEof));
                }
                chunk.truncate(n);
                Ok(Some((
                    axum::body::Bytes::from(chunk),
                    (file, left - n as u64, pin),
                )))
            },
        );
        axum::body::Body::from_stream(chunks)
    };
    response
        .header(header::CONTENT_LENGTH, len)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn byte_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let end = size.checked_sub(1)?;
    if first.is_empty() {
        let suffix = number(last)?;
        return (suffix > 0).then(|| (size.saturating_sub(suffix), end));
    }
    let start = number(first)?;
    let last = if last.is_empty() {
        end
    } else {
        number(last)?.min(end)
    };
    (start <= last).then_some((start, last))
}
