//! MusicBrainz as a [`Catalogue`]: asks its web service about a CD by its
//! disc ID and hands the reply over (merging pages into one reply when a disc
//! has more than 25 releases). See "MusicBrainz lookups" in
//! docs/internals/corrections.md. The core keeps each of those replies whole
//! and reads it itself, so that a reply kept once can be read again without
//! this crate or the network.
//!
//! It is a [`CreditSource`](ritornel_source::CreditSource) too, over the same
//! client and limits: it asks about a release by its MusicBrainz ID, reads
//! the reply here ([`read_release`]), and hands over its credits. And it is a
//! [`DiscSource`](ritornel_source::DiscSource): it reads the reply to that
//! same disc lookup here ([`read_disc`]), for what tells an album by it. As an
//! [`AlbumSource`](ritornel_source::AlbumSource) it searches for an album by name
//! and lists the editions of one.
//!
//! Asked about an artist ([`MusicBrainz::subject_links`]), it says what they are
//! and where else they are known, so that other services can be asked for
//! pictures of them.
//!
//! [`CoverArtArchive`] is another service, asked by MusicBrainz's IDs through a
//! client of its own.
//!
//! What leaves the machine is the disc ID, table of contents, release ID,
//! release group ID, artist ID, or the names of an album and its artist, and the fixed
//! inclusions, under a User-Agent that names Ritornel and its version and
//! nothing about who runs it.

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

mod album;
mod artist;
mod covers;
mod details;
mod disc;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod release;
mod server;

use std::collections::HashSet;
use std::time::Duration;

use ritornel_source::client::Client;
pub use ritornel_source::client::USER_AGENT;
use ritornel_source::{BoxFuture, Catalogue, Description, Error, Priority, Question, Reply};
use serde_json::Value;

pub use crate::album::{read_album, read_search};
pub use crate::covers::CoverArtArchive;
pub use crate::details::{RIP_RELEASE_INCLUDES, read_release_details};
pub use crate::disc::{read_close, read_disc};
pub use crate::release::{RELEASE_INCLUDES, page, read_release, takes};
pub use crate::server::{Server, ServerError};

/// How its roles are worded on an album's page, for the domain's `Words`.
pub const ROLE_WORDS: &str = include_str!("words.toml");

/// What it goes by, which never changes.
pub const KEY: &str = "musicbrainz";

/// What it is called.
pub const NAME: &str = "MusicBrainz";

/// What a disc lookup asks to be included: each release's credits, its
/// album, and its tracks' recordings.
pub const DISC_INCLUDES: &str = "artist-credits+release-groups+recordings";

/// MusicBrainz, and a little under the request a second that it takes from
/// one address on average. At one a second exactly, a request that arrives a
/// little sooner after the last than it was sent is one too many, and over
/// the limit it refuses every request
/// (<https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting>).
const DESCRIPTION: Description = Description {
    key: KEY,
    name: NAME,
    pace: Duration::from_millis(1_100),
    concurrency: 1,
    backoff: &[
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(8),
        Duration::from_secs(16),
        Duration::from_secs(30),
    ],
};

/// The most a reply may hold. One about a disc, with every release that
/// holds it and their recordings, is far smaller; a larger one is not
/// kept.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// The most releases MusicBrainz returns per page of a disc ID lookup:
/// `/ws/2/discid/` defaults to and caps `limit` at 25.
const PAGE_LIMIT: usize = 25;

/// The most pages one disc lookup may fetch before giving up.
const MAX_PAGES: usize = 100;

/// MusicBrainz, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct MusicBrainz {
    client: Client,
    /// With the pace in force.
    description: Description,
}

impl MusicBrainz {
    /// The client of this server. Nothing is sent.
    pub fn new(server: &Server) -> Result<Self, Error> {
        let description = Description {
            pace: server.pace(),
            ..DESCRIPTION
        };
        let client = Client::new(&description, server.url(), None)?;
        Ok(Self {
            client,
            description,
        })
    }

    /// The client of a fake at a loopback address, with no pause but one it
    /// asks for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str) -> Result<Self, Error> {
        let description = Description {
            pace: Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        let client = Client::on_loopback(&description, url, None)?;
        Ok(Self {
            client,
            description,
        })
    }
}

/// Whether a reply is MusicBrainz's own answer that it has nothing by an ID:
/// its JSON for a 404. Any other 404 is from something else, or is about the
/// request, and is a failure.
fn is_not_found(reply: &Reply) -> Result<bool, Error> {
    if reply.status != 404 {
        return Ok(false);
    }
    let body: Option<Value> = serde_json::from_str(&reply.body).ok();
    if body.is_some_and(|body| body.get("error").and_then(Value::as_str) == Some("Not Found")) {
        return Ok(true);
    }
    Err(Error::source(
        "MusicBrainz's reply that there is nothing was not its own (404)",
    ))
}

/// Whether text is a disc ID: 28 characters of MusicBrainz's alphabet.
fn is_disc_id(text: &str) -> bool {
    text.len() == 28
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl Catalogue for MusicBrainz {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

    fn description(&self) -> &Description {
        &self.description
    }

    fn disc(&self, disc_id: &str) -> Question {
        Question {
            kind: "disc",
            key: disc_id.to_owned(),
            includes: DISC_INCLUDES,
        }
    }

    fn ask<'a>(
        &'a self,
        question: &'a Question,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        self.client.operation(self.ask_disc(question, priority))
    }

    fn stop(&self) {
        self.client.stop();
    }
}

impl MusicBrainz {
    fn disc_path(question: &Question, offset: usize) -> String {
        // CD stubs are left out: they are not releases. MusicBrainz defaults
        // to `limit=25` and `offset=0` on `/ws/2/discid/`.
        let mut url = format!(
            "discid/{}?inc={}&cdstubs=no&fmt=json",
            question.key, question.includes
        );
        if offset > 0 {
            url.push_str(&format!("&limit={PAGE_LIMIT}&offset={offset}"));
        }
        url
    }

    async fn ask_disc(&self, question: &Question, priority: Priority) -> Result<Reply, Error> {
        if question.kind != "disc"
            || question.includes != DISC_INCLUDES
            || !is_disc_id(&question.key)
        {
            return Err(Error::source("MusicBrainz is asked only about a disc ID"));
        }
        let mut lookup = self.client.join(priority);
        let first = lookup
            .get(&Self::disc_path(question, 0), MAX_REPLY_BYTES)
            .await?;
        if first.status != 200 {
            return Ok(first);
        }
        let disc_id = question.key.clone();
        let (first, paged) = tokio::task::spawn_blocking(move || start_paging(first, &disc_id))
            .await
            .map_err(|_| Error::source("MusicBrainz reply task stopped"))??;
        let Some(mut state) = paged else {
            return Ok(first);
        };
        let mut fetched_bytes = first.body.len();
        for page in 1..MAX_PAGES {
            let budget = MAX_REPLY_BYTES.saturating_sub(fetched_bytes);
            let next = lookup
                .get(&Self::disc_path(question, state.offset), budget)
                .await?;
            if next.status != 200 {
                return Err(Error::source(format!(
                    "MusicBrainz failed ({}) on page at offset {}",
                    next.status, state.offset
                )));
            }
            fetched_bytes = fetched_bytes.saturating_add(next.body.len());
            let disc_id = question.key.clone();
            let (next_state, page_len) =
                tokio::task::spawn_blocking(move || append_page(state, &next.body, &disc_id))
                    .await
                    .map_err(|_| Error::source("MusicBrainz reply task stopped"))??;
            state = next_state;
            if page_len == 0 && page == 1 {
                return Ok(first);
            }
            if page_len < PAGE_LIMIT {
                return encode_merged(state.merged).await;
            }
        }
        Err(Error::source("MusicBrainz returned too many pages"))
    }
}

struct PageState {
    merged: Value,
    seen_ids: HashSet<String>,
    offset: usize,
}

fn start_paging(first: Reply, disc_id: &str) -> Result<(Reply, Option<PageState>), Error> {
    let invalid = || Error::unreadable("MusicBrainz's reply could not be read");
    let merged: Value = serde_json::from_str(&first.body).map_err(|_| invalid())?;
    let releases = merged
        .get("releases")
        .and_then(Value::as_array)
        .filter(|_| merged.get("id").and_then(Value::as_str) == Some(disc_id))
        .ok_or_else(invalid)?;
    if releases.len() < PAGE_LIMIT {
        return Ok((first, None));
    }
    let offset = releases.len();
    let seen_ids = releases
        .iter()
        .filter_map(|release| release.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    Ok((
        first,
        Some(PageState {
            merged,
            seen_ids,
            offset,
        }),
    ))
}

fn append_page(
    mut state: PageState,
    body: &str,
    disc_id: &str,
) -> Result<(PageState, usize), Error> {
    let mut parsed: Value = serde_json::from_str(body)
        .map_err(|_| Error::source("MusicBrainz's page reply was not valid JSON"))?;
    if parsed.get("id").and_then(Value::as_str) != Some(disc_id) {
        return Err(Error::source(
            "MusicBrainz's page reply was about another disc",
        ));
    }
    let Some(page_releases) = parsed
        .get_mut("releases")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
    else {
        return Err(Error::source("MusicBrainz's page reply had no releases"));
    };
    let page_len = page_releases.len();
    if page_len == 0 {
        return Ok((state, 0));
    }
    let Some(all_releases) = state
        .merged
        .get_mut("releases")
        .and_then(Value::as_array_mut)
    else {
        return Err(Error::source("MusicBrainz's reply had no releases"));
    };
    for release in page_releases {
        if let Some(id) = release.get("id").and_then(Value::as_str)
            && !state.seen_ids.insert(id.to_owned())
        {
            return Err(Error::source("MusicBrainz returned a repeated release"));
        }
        all_releases.push(release);
    }
    state.offset = state.offset.saturating_add(page_len);
    Ok((state, page_len))
}

async fn encode_merged(merged: Value) -> Result<Reply, Error> {
    let body = tokio::task::spawn_blocking(move || serde_json::to_string(&merged))
        .await
        .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
        .map_err(|_| Error::source("could not encode merged MusicBrainz reply"))?;
    Ok(Reply { status: 200, body })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_source::fake::until;
    use tokio::time::Instant;

    use super::*;
    use crate::fake::FakeMusicBrainz;

    const DISC: &str = "49HHV7Eb8UKF3aQiNmu1GR8vKTY-";

    async fn lookup(musicbrainz: &MusicBrainz) -> Result<Reply, Error> {
        let question = musicbrainz.disc(DISC);
        musicbrainz.ask(&question, Priority::Interactive).await
    }

    #[tokio::test]
    async fn stopping_interrupts_a_request_waiting_for_the_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let catalogue = std::sync::Arc::new(MusicBrainz::on_loopback(&url).unwrap());
        let asking = catalogue.clone();
        let request = tokio::spawn(async move { lookup(&asking).await });
        let (_unanswered, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept())
            .await
            .expect("the catalogue never connected")
            .unwrap();
        catalogue.stop();
        assert_eq!(
            request.await.unwrap().unwrap_err().to_string(),
            "MusicBrainz lookup stopped"
        );
    }

    #[tokio::test]
    async fn a_disc_is_asked_for_once_with_its_inclusions_and_the_reply_comes_back_whole() {
        let fake = FakeMusicBrainz::start();
        fake.reply(
            DISC,
            200,
            r#"{"id":"49HHV7Eb8UKF3aQiNmu1GR8vKTY-","releases":[]}"#,
        );
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let question = musicbrainz.disc(DISC);
        let reply = musicbrainz
            .ask(&question, Priority::Interactive)
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.body,
            r#"{"id":"49HHV7Eb8UKF3aQiNmu1GR8vKTY-","releases":[]}"#
        );
        let seen = fake.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].path,
            format!(
                "/ws/2/discid/{DISC}?inc=artist-credits+release-groups+recordings&cdstubs=no&fmt=json"
            )
        );
        assert_eq!(seen[0].user_agent, USER_AGENT);
        assert!(
            USER_AGENT.starts_with("Ritornel/") && USER_AGENT.ends_with("( https://ritornel.app )")
        );
    }

    #[tokio::test]
    async fn a_reply_too_large_to_keep_is_a_failure() {
        let fake = FakeMusicBrainz::start();
        let large = format!(
            r#"{{"id":"{DISC}","pad":"{}"}}"#,
            "x".repeat(MAX_REPLY_BYTES)
        );
        fake.reply(DISC, 200, &large);
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let failed = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(failed.to_string(), "MusicBrainz's reply was too large");
    }

    #[tokio::test]
    async fn no_such_disc_is_a_reply_and_a_busy_service_is_a_failure() {
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 404, r#"{"error":"Not Found"}"#);
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let reply = lookup(&musicbrainz).await.unwrap();
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (404, r#"{"error":"Not Found"}"#)
        );

        fake.reply(DISC, 503, "slow down");
        let busy = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            busy.to_string(),
            "MusicBrainz is busy (503): ask again later"
        );
        fake.reply(DISC, 400, "bad");
        let refused = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "MusicBrainz will not take this request (400)"
        );
        // A page from something in the way is no reply.
        fake.reply_as(
            DISC,
            200,
            "text/html",
            "<html>Sign in to the network</html>",
        );
        let page = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(page.to_string(), "MusicBrainz's reply (200) was not JSON");
    }

    #[tokio::test]
    async fn script_is_neither_a_disc_nor_word_that_there_is_none() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        for status in [200, 404] {
            fake.reply_as(DISC, status, "text/javascript", r#"{"error":"Not Found"}"#);
            let failed = lookup(&musicbrainz).await.unwrap_err();
            let why = format!("MusicBrainz's reply ({status}) was not JSON");
            assert_eq!(failed, Error::source(why));
        }
    }

    #[tokio::test]
    async fn only_a_disc_id_is_sent_and_only_to_loopback_in_a_test() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let wrong = Question {
            kind: "disc",
            key: "../../somewhere?x=1".to_owned(),
            includes: DISC_INCLUDES,
        };
        assert!(
            musicbrainz
                .ask(&wrong, Priority::Interactive)
                .await
                .is_err()
        );
        let other = Question {
            includes: "everything",
            ..musicbrainz.disc(DISC)
        };
        assert!(
            musicbrainz
                .ask(&other, Priority::Interactive)
                .await
                .is_err()
        );
        assert!(fake.seen().is_empty());
        assert!(MusicBrainz::on_loopback("https://example.com/ws/2/").is_err());
    }

    /// Waits for the network with the clock standing still: a paused one would
    /// run out a request's timeout.
    async fn ended(asking: tokio::task::JoinHandle<Result<Reply, Error>>) {
        until("ended the lookup", || asking.is_finished()).await;
        asking.await.unwrap().unwrap();
    }

    fn asks(musicbrainz: &Arc<MusicBrainz>) -> tokio::task::JoinHandle<Result<Reply, Error>> {
        let musicbrainz = Arc::clone(musicbrainz);
        tokio::spawn(async move { lookup(&musicbrainz).await })
    }

    /// The client of a server that the settings name.
    fn mirror(fake: &FakeMusicBrainz, pace_ms: Option<u32>) -> MusicBrainz {
        let server = Server::new(Some(&fake.base_url()), pace_ms);
        MusicBrainz::new(&server.unwrap()).unwrap()
    }

    #[test]
    fn pace_in_force_and_backoff_are_the_ones_declared() {
        let fake = FakeMusicBrainz::start();
        for (pace_ms, pace) in [(None, 1_100), (Some(7), 7), (Some(0), 0)] {
            let musicbrainz = mirror(&fake, pace_ms);
            for declared in [
                Catalogue::description(&musicbrainz),
                ritornel_source::CreditSource::description(&musicbrainz),
                ritornel_source::DiscSource::description(&musicbrainz),
            ] {
                assert_eq!(declared.pace, Duration::from_millis(pace));
                assert_eq!(declared.backoff, [2, 4, 8, 16, 30].map(Duration::from_secs));
            }
        }
    }

    /// On the real clock: the request that is refused is on the network, and
    /// a paused clock would not wait for it.
    #[tokio::test]
    async fn another_server_that_refuses_is_left_alone_too() {
        let fake = FakeMusicBrainz::start();
        fake.refuse_once(DISC, 0, 503, &[]);
        let musicbrainz = mirror(&fake, Some(0));
        let began = Instant::now();
        lookup(&musicbrainz).await.unwrap();
        assert!(began.elapsed() >= Duration::from_secs(2));
        assert_eq!(fake.seen().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn another_server_is_asked_as_fast_as_it_allows() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = Arc::new(mirror(&fake, Some(0)));
        let began = Instant::now();
        for _ in 0..3 {
            ended(asks(&musicbrainz)).await;
        }
        assert_eq!((fake.seen().len(), began.elapsed()), (3, Duration::ZERO));
        assert_eq!(fake.seen()[0].user_agent, USER_AGENT);
    }

    #[tokio::test(start_paused = true)]
    async fn default_pace_is_kept_at_another_server() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = Arc::new(mirror(&fake, None));
        let began = Instant::now();
        ended(asks(&musicbrainz)).await;
        let next = asks(&musicbrainz);
        // sleep: a paused clock moves only once every other task waits, so a
        // request that could start sooner has.
        tokio::time::sleep_until(began + Duration::from_millis(1_099)).await;
        assert_eq!(fake.seen().len(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        ended(next).await;
        assert_eq!(fake.seen().len(), 2);
    }

    fn disc_page(disc_id: &str, range: std::ops::Range<usize>) -> String {
        let releases: Vec<serde_json::Value> = range
            .map(|n| {
                serde_json::json!({
                    "id": format!("00000000-0000-4000-8000-{n:012}"),
                    "title": format!("Release {n}"),
                })
            })
            .collect();
        serde_json::json!({
            "id": disc_id,
            "sectors": 95312,
            "offset-count": 6,
            "offsets": [150, 15363, 32314, 46592, 63414, 80489],
            "releases": releases,
        })
        .to_string()
    }

    #[tokio::test]
    async fn disc_lookup_paginates_past_25_releases() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        fake.reply_page(DISC, 25, 200, &disc_page(DISC, 25..30));
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let reply = lookup(&musicbrainz).await.unwrap();
        assert_eq!(reply.status, 200);
        let parsed: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        let releases = parsed["releases"].as_array().unwrap();
        assert_eq!(releases.len(), 30);
        let ids: Vec<&str> = releases.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids[0], "00000000-0000-4000-8000-000000000000");
        assert_eq!(ids[29], "00000000-0000-4000-8000-000000000029");
        let seen = fake.seen();
        assert_eq!(seen.len(), 2);
        let base = format!("/ws/2/discid/{DISC}?inc={DISC_INCLUDES}&cdstubs=no&fmt=json");
        assert_eq!(seen[0].path, base);
        assert_eq!(seen[1].path, format!("{base}&limit=25&offset=25"));
    }

    #[tokio::test]
    async fn disc_lookup_at_exact_page_boundary_returns_first_page_verbatim() {
        let fake = FakeMusicBrainz::start();
        let first = disc_page(DISC, 0..25);
        fake.reply_page(DISC, 0, 200, &first);
        fake.reply_page(DISC, 25, 200, &disc_page(DISC, 0..0));
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let reply = lookup(&musicbrainz).await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, first);
        assert_eq!(fake.seen().len(), 2);
    }

    #[tokio::test]
    async fn disc_lookup_rejects_repeated_release_id_across_pages() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        // Overlaps release 24 from page 0: shifted pagination must fail instead
        // of silently dropping a release.
        fake.reply_page(DISC, 25, 200, &disc_page(DISC, 24..29));
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz returned a repeated release");

        // A service that ignores `offset` and repeats page 0 fails instead of looping.
        let stuck = FakeMusicBrainz::start();
        stuck.reply(DISC, 200, &disc_page(DISC, 0..25));
        let musicbrainz = MusicBrainz::on_loopback(&stuck.base_url()).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz returned a repeated release");
    }

    #[tokio::test]
    async fn disc_lookup_goes_on_when_a_follow_up_page_is_refused_at_first() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        fake.reply_page(DISC, 25, 200, &disc_page(DISC, 25..30));
        fake.refuse_once(DISC, 25, 503, &[]);
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let reply = lookup(&musicbrainz).await.unwrap();
        let parsed: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(parsed["releases"].as_array().unwrap().len(), 30);
        let paths = fake.seen().into_iter().map(|seen| seen.path);
        let later: Vec<bool> = paths.map(|path| path.ends_with("offset=25")).collect();
        assert_eq!(later, [false, true, true]);
    }

    #[tokio::test]
    async fn disc_lookup_fails_whole_request_when_follow_up_page_fails() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        fake.reply_page(DISC, 25, 503, "slow down");
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "MusicBrainz is busy (503): ask again later"
        );
        // The first page once, and the second five times.
        assert_eq!(fake.seen().len(), 6);

        // A 404 on a follow-up page after 200 on page 0 is also a failure.
        fake.reply_page(DISC, 25, 404, r#"{"error":"Not Found"}"#);
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "MusicBrainz failed (404) on page at offset 25"
        );

        // A follow-up page for another disc is rejected.
        fake.reply_page(
            DISC,
            25,
            200,
            &disc_page("YuBQA_w4y7cbiR1haQP4UVic4Ko-", 25..30),
        );
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "MusicBrainz's page reply was about another disc"
        );
    }

    #[tokio::test]
    async fn disc_lookup_merges_every_page_and_enforces_combined_size_limit() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        fake.reply_page(DISC, 25, 200, &disc_page(DISC, 25..50));
        fake.reply_page(DISC, 50, 200, &disc_page(DISC, 50..52));
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let reply = lookup(&musicbrainz).await.unwrap();
        let parsed: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(parsed["releases"].as_array().unwrap().len(), 52);

        // Combined size across pages is capped at MAX_REPLY_BYTES.
        let half_pad = "x".repeat(MAX_REPLY_BYTES / 2 + 1024);
        let mut page0: Value = serde_json::from_str(&disc_page(DISC, 0..25)).unwrap();
        page0["releases"][0]["pad"] = Value::String(half_pad.clone());
        let mut page1: Value = serde_json::from_str(&disc_page(DISC, 25..26)).unwrap();
        page1["releases"][0]["pad"] = Value::String(half_pad);
        let oversized = FakeMusicBrainz::start();
        oversized.reply_page(DISC, 0, 200, &page0.to_string());
        oversized.reply_page(DISC, 25, 200, &page1.to_string());
        let musicbrainz = MusicBrainz::on_loopback(&oversized.base_url()).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz's reply was too large");
    }
}
