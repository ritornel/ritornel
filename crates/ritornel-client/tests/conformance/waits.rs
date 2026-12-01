//! How long the client waits for a server that does not answer. Time stands
//! still but while every task waits, so each wait is measured exactly.

use std::time::Duration;

use ritornel_client::{Client, Error};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::Instant;

use crate::server::{ENDPOINT, connect, connect_holding, credential, pipe, within};

/// How long the client gives a connection, an upgrade or an HTTP exchange.
const IO_WAIT: Duration = Duration::from_secs(10);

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
    let long = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: 70000\r\n\r\n{}",
        "a".repeat(60_000)
    );
    for (sent, whole) in [
        ("", false),
        ("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\n{\"a", false),
        (&long, false),
        ("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}", true),
    ] {
        let (ours, mut theirs) = pipe();
        let (answer, ()) = tokio::join!(
            ritornel_client::get_over(ours, ENDPOINT, "/v1/descriptor", None),
            async {
                head(&mut theirs).await;
                let _ = theirs.write_all(sent.as_bytes()).await;
                drop(theirs);
            }
        );
        match answer {
            Ok(answer) => assert!(whole && answer.body == b"{}", "{answer:?}"),
            Err(Error::Transport(_) | Error::Protocol(_)) => assert!(!whole),
            Err(other) => panic!("{other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_download_goes_on_while_anything_comes_and_is_given_up_when_nothing_does() {
    let folder = tempfile::tempdir().unwrap();
    let credential = credential();
    for (chunks, whole) in [(4, true), (2, false)] {
        let (ours, mut theirs) = pipe();
        let to = folder.path().join(format!("{chunks}"));
        let begun = Instant::now();
        let pause = DOWNLOAD_IDLE - Duration::from_secs(1);
        let (written, ()) = tokio::join!(
            ritornel_client::download_over(ours, ENDPOINT, "/v1/audio", &credential, &to, 100),
            async {
                head(&mut theirs).await;
                theirs
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 16\r\n\r\n")
                    .await
                    .unwrap();
                for _ in 0..chunks {
                    // sleep: a slow server, on time that stands still.
                    tokio::time::sleep(pause).await;
                    theirs.write_all(b"abcd").await.unwrap();
                }
                let_go(&mut theirs).await;
            }
        );
        if whole {
            assert_eq!(written.unwrap(), 16);
            assert_eq!(std::fs::read(&to).unwrap(), b"abcdabcdabcdabcd");
            assert_eq!(begun.elapsed(), pause * chunks);
        } else {
            assert!(matches!(written, Err(Error::Transport(_))), "{written:?}");
            assert_eq!(begun.elapsed(), pause * chunks + DOWNLOAD_IDLE);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_dropped_lets_go_of_a_server_that_reads_nothing() {
    let (client, mut server) = connect_holding(64).await;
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
    // The server looks again only once the client has had time to close.
    // sleep: the time it is given, on time that stands still.
    tokio::time::sleep(Duration::from_secs(5)).await;
    server.gone_without_a_word().await;
    assert_eq!(
        begun.elapsed(),
        Duration::from_secs(5),
        "it was gone by then"
    );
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
