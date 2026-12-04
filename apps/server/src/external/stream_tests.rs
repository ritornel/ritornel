use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::stream::StreamFile;
use crate::{
    Bounds, Listen,
    listener::{self, Listening},
    testing::core,
    ticket::Tickets,
};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use ritornel_engine::{OsEntropy, playback::FileFacts};

async fn request(
    http: &Client<HttpConnector, Body>,
    method: Method,
    url: String,
    range: Option<&str>,
) -> hyper::Response<hyper::body::Incoming> {
    let mut req = Request::builder().method(method).uri(url);
    if let Some(range) = range {
        req = req.header(header::RANGE, range);
    }
    http.request(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn stream_capabilities_check_the_peer_open_file_ranges_and_revocation() {
    let (core, scratch) = core();
    let core = Arc::new(core);
    let listen = Listen::on_port(0);
    let bounds = Bounds::default();
    let server = Listening::start(
        core.clone(),
        Tickets::new(Arc::new(OsEntropy), bounds.ticket_life),
        listener::bind(listen).await.unwrap(),
        listen,
        bounds,
    )
    .unwrap();
    let endpoint: SocketAddr = server.endpoint();
    let http = Client::builder(TokioExecutor::new()).build_http();
    let path = scratch.path().join("audio.flac");
    std::fs::write(&path, b"abcdefghij").unwrap();
    let facts = FileFacts::of(&path.metadata().unwrap());
    let art = ritornel_contract::Id::from_bytes([7; 16]);
    let cached = core.cover_path(art, 768);
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    let jpeg = b"cached 768 px JPEG";
    std::fs::write(cached, jpeg).unwrap();
    let hits = Arc::new(AtomicU64::new(0));
    let issue = |ip: Ipv4Addr, art_id| {
        let lease = core.stream_tokens.reserve().unwrap();
        lease
            .publish(Arc::new(StreamFile {
                path: path.clone(),
                facts,
                mime: "audio/flac".into(),
                allowed_audio_ip: ip.into(),
                art_id,
                audio_hits: hits.clone(),
            }))
            .unwrap();
        lease
    };
    let own = issue(Ipv4Addr::LOCALHOST, None);
    let audio = own.url(endpoint, "track.flac");
    let get = request(&http, Method::GET, audio.clone(), None).await;
    assert_eq!(get.status(), StatusCode::OK);
    for (h, v) in [
        ("accept-ranges", "bytes"),
        ("content-type", "audio/flac"),
        ("content-length", "10"),
        ("transfermode.dlna.org", "Streaming"),
        ("contentfeatures.dlna.org", super::upnp::FEATURES),
    ] {
        assert_eq!(get.headers()[h], v);
    }
    assert_eq!(
        to_bytes(Body::new(get.into_body()), 10)
            .await
            .unwrap()
            .as_ref(),
        b"abcdefghij"
    );
    for (range, expected, content_range) in [
        ("bytes=0-", "abcdefghij", "bytes 0-9/10"),
        ("bytes=2-5", "cdef", "bytes 2-5/10"),
        ("bytes=-2", "ij", "bytes 8-9/10"),
        ("bytes=7-", "hij", "bytes 7-9/10"),
    ] {
        let part = request(&http, Method::GET, audio.clone(), Some(range)).await;
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.headers()["content-range"], content_range);
        assert_eq!(
            to_bytes(Body::new(part.into_body()), 10)
                .await
                .unwrap()
                .as_ref(),
            expected.as_bytes()
        );
    }
    assert_eq!(hits.load(Ordering::Relaxed), 5);
    let head = request(&http, Method::HEAD, audio.clone(), None).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["content-length"], "10");
    assert!(
        to_bytes(Body::new(head.into_body()), 0)
            .await
            .unwrap()
            .is_empty()
    );
    let head_part = request(&http, Method::HEAD, audio.clone(), Some("bytes=2-5")).await;
    assert_eq!(head_part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(head_part.headers()["content-range"], "bytes 2-5/10");
    assert_eq!(head_part.headers()["content-length"], "4");
    assert!(
        to_bytes(Body::new(head_part.into_body()), 0)
            .await
            .unwrap()
            .is_empty()
    );
    let head_unsat = request(&http, Method::HEAD, audio.clone(), Some("bytes=999-")).await;
    assert_eq!(head_unsat.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(head_unsat.headers()["content-range"], "bytes */10");
    assert!(
        to_bytes(Body::new(head_unsat.into_body()), 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        request(&http, Method::GET, audio.clone(), Some("bytes=999-"))
            .await
            .status(),
        StatusCode::RANGE_NOT_SATISFIABLE
    );
    assert_eq!(hits.load(Ordering::Relaxed), 5);
    let other = issue(Ipv4Addr::new(192, 168, 1, 2), Some(art));
    assert_eq!(
        request(&http, Method::GET, other.url(endpoint, "track.flac"), None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&http, Method::GET, own.url(endpoint, "cover.jpg"), None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let cover = other.url(endpoint, "cover.jpg");
    let image = request(&http, Method::GET, cover.clone(), None).await;
    assert_eq!(image.status(), StatusCode::OK);
    assert_eq!(image.headers()["content-type"], "image/jpeg");
    assert_eq!(
        to_bytes(Body::new(image.into_body()), 100)
            .await
            .unwrap()
            .as_ref(),
        jpeg
    );
    assert_eq!(
        request(&http, Method::GET, own.url(endpoint, "config.toml"), None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    drop(other);
    assert_eq!(
        request(&http, Method::GET, cover, None).await.status(),
        StatusCode::NOT_FOUND
    );
    std::fs::write(&path, b"replaced audio").unwrap();
    assert_eq!(
        request(&http, Method::HEAD, audio.clone(), None)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&http, Method::GET, audio.clone(), None)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(hits.load(Ordering::Relaxed), 5);
    drop(own);
    assert_eq!(
        request(&http, Method::GET, audio, None).await.status(),
        StatusCode::NOT_FOUND
    );
    server.stop().await;
}

#[tokio::test]
async fn only_successful_renderer_track_gets_carry_the_write_exemption() {
    use axum::{
        extract::{Path, State},
        http::HeaderMap,
    };
    let (core, scratch) = core();
    let core = Arc::new(core);
    let peer: SocketAddr = "127.0.0.1:3333".parse().unwrap();
    let other: SocketAddr = "127.0.0.2:3333".parse().unwrap();
    let path = scratch.path().join("track.flac");
    std::fs::write(&path, b"track").unwrap();
    let art = ritornel_contract::Id::from_bytes([7; 16]);
    let cover = core.cover_path(art, 768);
    std::fs::create_dir_all(cover.parent().unwrap()).unwrap();
    std::fs::write(cover, b"cached JPEG").unwrap();
    let lease = core.stream_tokens.reserve().unwrap();
    lease
        .publish(Arc::new(StreamFile {
            path: path.clone(),
            facts: FileFacts::of(&path.metadata().unwrap()),
            mime: "audio/flac".into(),
            allowed_audio_ip: peer.ip(),
            art_id: Some(art),
            audio_hits: Default::default(),
        }))
        .unwrap();
    let url = lease.url(peer, "track.flac");
    let token = url.rsplit('/').nth(1).unwrap();
    let check = async |method, peer, name: &str, range: Option<&str>, expected| {
        let mut headers = HeaderMap::new();
        if let Some(range) = range {
            headers.insert(header::RANGE, range.parse().unwrap());
        }
        let response = listener::stream_file(
            State(core.clone()),
            listener::Transport::new(peer, false),
            Path((token.into(), name.into())),
            method,
            headers,
        )
        .await;
        let exempt = response
            .extensions()
            .get::<listener::RendererAudio>()
            .is_some();
        assert_eq!((response.status().as_u16(), exempt), expected, "{name}");
    };
    let track = "track.flac";
    check(Method::GET, peer, track, None, (200, true)).await;
    check(Method::GET, peer, track, Some("bytes=1-"), (206, true)).await;
    check(Method::HEAD, peer, track, None, (200, false)).await;
    check(Method::GET, other, track, None, (403, false)).await;
    check(Method::GET, peer, track, Some("bytes=999-"), (416, false)).await;
    check(Method::GET, peer, "cover.jpg", None, (200, false)).await;
    std::fs::write(path, b"replacement track").unwrap();
    check(Method::GET, peer, track, None, (409, false)).await;
}

#[tokio::test]
async fn revocation_and_shutdown_cut_off_an_open_response_between_chunks() {
    use axum::extract::{Path, State};
    use futures_util::StreamExt;
    let (core, scratch) = core();
    let core = Arc::new(core);
    let path = scratch.path().join("audio.flac");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(4 * 1024 * 1024).unwrap();
    let peer: SocketAddr = "127.0.0.1:3333".parse().unwrap();
    let grant = Arc::new(StreamFile {
        path,
        facts: FileFacts::of(&file.metadata().unwrap()),
        mime: "audio/flac".into(),
        allowed_audio_ip: peer.ip(),
        art_id: None,
        audio_hits: Default::default(),
    });
    for shutdown in [false, true] {
        let lease = core.stream_tokens.reserve().unwrap();
        lease.publish(grant.clone()).unwrap();
        let url = lease.url(peer, "track.flac");
        let token = url.rsplit('/').nth(1).unwrap();
        let get = || {
            listener::stream_file(
                State(core.clone()),
                listener::Transport::new(peer, false),
                Path((token.into(), "track.flac".into())),
                Method::GET,
                Default::default(),
            )
        };
        let response = get().await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let chunk = body.next().await.unwrap().unwrap();
        assert!(!chunk.is_empty() && (chunk.len() as u64) < grant.facts.size_bytes);
        if shutdown {
            core.close_sessions();
        } else {
            drop(lease);
        }
        assert!(body.next().await.unwrap().is_err());
        assert!(body.next().await.is_none());
        assert_eq!(get().await.status(), StatusCode::NOT_FOUND);
    }
    assert!(
        core.stream_tokens
            .reserve()
            .unwrap()
            .publish(grant)
            .is_err()
    );
}
