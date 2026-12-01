//! How long the client waits for a server that does not answer. Time stands
//! still but while every task waits, so each wait is measured exactly.

use std::time::Duration;

use ritornel_client::{Client, Connection, Error};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::Instant;

use crate::server::{CLOSE_WAIT, ENDPOINT, connect, connect_watched, credential, pipe, within};

/// How long the client gives a connection, an upgrade or an HTTP exchange.
const IO_WAIT: Duration = Duration::from_secs(10);

/// The most of an answer the client reads.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// How long it goes on with a download of which nothing comes.
const DOWNLOAD_IDLE: Duration = Duration::from_secs(30);

/// Reads the head of a request.
async fn head(stream: &mut DuplexStream) -> String {
    let mut read = Vec::new();
    while !read.ends_with(b"\r\n\r\n") {
        read.push(within("sent a request", stream.read_u8()).await.unwrap());
    }
    String::from_utf8(read).unwrap()
}

/// Waits until the client has let the connection go.
async fn let_go(stream: &mut DuplexStream) {
    let mut left = Vec::new();
    let _ = within("let go", stream.read_to_end(&mut left)).await;
}

fn timed_out<T: std::fmt::Debug>(answer: &Result<T, Error>) -> bool {
    matches!(answer, Err(Error::Transport(why)) if why.contains("timed out"))
}

#[tokio::test(start_paused = true)]
async fn an_upgrade_that_is_never_answered_is_given_up_when_its_time_is_up() {
    let (ours, mut theirs) = pipe();
    let begun = Instant::now();
    let credential = credential();
    let (client, ()) = tokio::join!(Client::connect_over(ours, ENDPOINT, &credential), async {
        assert!(head(&mut theirs).await.starts_with("GET /v1/ws HTTP/1.1"));
        let_go(&mut theirs).await;
    });
    assert!(timed_out(&client), "{client:?}");
    assert_eq!(begun.elapsed(), IO_WAIT);
}

#[tokio::test(start_paused = true)]
async fn an_upgrade_that_is_refused_or_cut_off_says_which_at_once() {
    for status in [401, 403, 503] {
        let (ours, mut theirs) = pipe();
        let credential = credential();
        let (client, ()) = tokio::join!(Client::connect_over(ours, ENDPOINT, &credential), async {
            head(&mut theirs).await;
            let answer = format!("HTTP/1.1 {status} No\r\ncontent-length: 0\r\n\r\n");
            theirs.write_all(answer.as_bytes()).await.unwrap();
        });
        assert!(
            matches!(client, Err(Error::Refused { status: said }) if said == status),
            "{client:?}"
        );
    }
    for sent in ["", "HTTP/1.1 101 Swit"] {
        let (ours, mut theirs) = pipe();
        let credential = credential();
        let (client, ()) = tokio::join!(Client::connect_over(ours, ENDPOINT, &credential), async {
            head(&mut theirs).await;
            theirs.write_all(sent.as_bytes()).await.unwrap();
            drop(theirs);
        });
        assert!(matches!(client, Err(Error::Transport(_))), "{client:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_route_that_stops_answering_is_given_up_when_its_time_is_up() {
    for sent in [
        "",
        "HTTP/1.1 200 OK\r\ncontent-le",
        "HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"half\":",
    ] {
        let (ours, mut theirs) = pipe();
        let begun = Instant::now();
        let (answer, ()) = tokio::join!(
            ritornel_client::get_over(ours, ENDPOINT, "/v1/descriptor", None),
            async {
                head(&mut theirs).await;
                theirs.write_all(sent.as_bytes()).await.unwrap();
                let_go(&mut theirs).await;
            }
        );
        assert!(timed_out(&answer), "{sent:?}: {answer:?}");
        assert_eq!(begun.elapsed(), IO_WAIT, "{sent:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_cut_off_or_too_long_is_never_taken_for_a_whole_one() {
    let whole_of = |length: usize| {
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
        head + &"a".repeat(length)
    };
    for (sent, whole) in [
        (String::new(), None),
        (
            "HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\n{\"a".to_owned(),
            None,
        ),
        // Whole, and more than is read of one.
        (whole_of(70_000), None),
        (whole_of(MAX_BODY_BYTES + 1), None),
        (whole_of(MAX_BODY_BYTES), Some(MAX_BODY_BYTES)),
        (whole_of(2), Some(2)),
    ] {
        // It holds each whole, so all of it is sent however little is read.
        let (ours, mut theirs) = tokio::io::duplex(128 * 1024);
        let (answer, ()) = tokio::join!(
            ritornel_client::get_over(ours, ENDPOINT, "/v1/descriptor", None),
            async {
                head(&mut theirs).await;
                theirs.write_all(sent.as_bytes()).await.unwrap();
                drop(theirs);
            }
        );
        match (answer, whole) {
            (Ok(answer), Some(length)) => assert_eq!(answer.body, vec![b'a'; length]),
            (Err(Error::Transport(_) | Error::Protocol(_)), None) => {}
            (other, _) => panic!("{} bytes sent: {other:?}", sent.len()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_range_goes_on_while_anything_comes_and_is_given_up_when_nothing_does() {
    let credential = credential();
    let part = "206 Partial Content\r\ncontent-range: bytes 16-31/100\r\ncontent-length: 16";
    // As a server answers that takes no ranges.
    let all = "200 OK\r\ncontent-length: 16";
    for (answer, whole, total) in [(part, false, 100), (all, true, 16)] {
        for (chunks, comes) in [(4, true), (2, false)] {
            let (ours, mut theirs) = pipe();
            let begun = Instant::now();
            let pause = DOWNLOAD_IDLE - Duration::from_secs(1);
            let (read, ()) = tokio::join!(
                async {
                    let mut connection = Connection::over(ours, ENDPOINT).await?;
                    let mut ranged = connection
                        .get_range("/v1/audio", &credential, 16..32)
                        .await?;
                    assert_eq!((ranged.is_whole(), ranged.total()), (whole, total));
                    let mut read = Vec::new();
                    while let Some(chunk) = ranged.chunk().await? {
                        read.extend_from_slice(&chunk);
                    }
                    Ok::<_, Error>(read)
                },
                async {
                    let asked = head(&mut theirs).await;
                    assert!(asked.contains("range: bytes=16-31\r\n"), "{asked}");
                    let answer = format!("HTTP/1.1 {answer}\r\n\r\n");
                    theirs.write_all(answer.as_bytes()).await.unwrap();
                    for _ in 0..chunks {
                        // sleep: a slow server, on time that stands still.
                        tokio::time::sleep(pause).await;
                        theirs.write_all(b"abcd").await.unwrap();
                    }
                    let_go(&mut theirs).await;
                }
            );
            if comes {
                assert_eq!(read.unwrap(), b"abcdabcdabcdabcd");
                assert_eq!(begun.elapsed(), pause * chunks);
            } else {
                assert!(matches!(read, Err(Error::Transport(_))), "{read:?}");
                assert_eq!(begun.elapsed(), pause * chunks + DOWNLOAD_IDLE);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_dropped_lets_go_of_a_server_that_reads_nothing() {
    let (client, server, let_go) = connect_watched(64).await;
    {
        // More than the connection holds: the call stays half written.
        let large = json!({ "name": "a".repeat(4096) });
        let call = client.call_raw("jobs.list", large);
        // sleep: the call is left waiting, on time that stands still.
        let waited = tokio::time::timeout(Duration::from_secs(1), call).await;
        assert!(waited.is_err(), "{waited:?}");
    }
    let begun = Instant::now();
    drop(client);
    // The server has read nothing, so there is no room to say goodbye in.
    let gone = within("let go", let_go).await;
    assert!(gone.is_err(), "the channel closes with the connection");
    assert_eq!(begun.elapsed(), CLOSE_WAIT);
    drop(server);
}

#[tokio::test(start_paused = true)]
async fn a_call_waits_as_long_as_its_caller_does_and_the_connection_goes_on() {
    let (client, mut server) = connect().await;
    let begun = Instant::now();
    let long = Duration::from_secs(300);
    let (slow, quick, ()) = within("answered", async {
        tokio::join!(
            client.call_raw("corrections.lookup", json!({})),
            async {
                let quick = client.call_raw("players.list", json!({})).await;
                assert!(begun.elapsed() < long);
                quick
            },
            async {
                let slow = server.asked("corrections.lookup").await;
                let quick = server.asked("players.list").await;
                server.answer(&quick, json!({ "for": "players" })).await;
                // sleep: a slow call, on time that stands still.
                tokio::time::sleep(long).await;
                server.answer(&slow, json!({ "for": "lookup" })).await;
            }
        )
    })
    .await;
    assert_eq!(quick.unwrap(), json!({ "for": "players" }));
    assert_eq!(slow.unwrap(), json!({ "for": "lookup" }));
}
