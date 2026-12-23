//! MusicBrainz as a [`Catalogue`]: asks its web service about a CD by its
//! disc ID and hands the reply over (merging pages into one reply when a disc
//! has more than 25 releases). See "MusicBrainz lookups" in
//! docs/internals/corrections.md. The core keeps each of those replies whole
//! and reads it itself, so that a reply kept once can be read again without
//! this crate or the network.
//!
//! It is a [`CreditSource`] too: it asks about a release by its MusicBrainz
//! ID, reads the reply here ([`read_release`]), and hands over its credits.
//!
//! What leaves the machine is the disc ID or release ID and the fixed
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

#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod limiter;
mod release;

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use reqwest::header::{CONTENT_TYPE, DATE, HeaderMap, HeaderName, RETRY_AFTER};
use ritornel_source::{
    BoxFuture, Catalogue, CreditDescription, CreditSource, Description, Error, ExternalId,
    Priority, Question, ReleaseCredits, Reply,
};
use serde_json::Value;

use crate::limiter::{Limiter, Place};
pub use crate::release::{RELEASE_INCLUDES, RELEASE_READER_VERSION, read_release};

/// The User-Agent every request carries, as MusicBrainz asks: the program,
/// its version and where to learn about it.
pub const USER_AGENT: &str = concat!(
    "Ritornel/",
    env!("CARGO_PKG_VERSION"),
    " ( https://ritornel.app )"
);

/// Where MusicBrainz's web service is.
const BASE_URL: &str = "https://musicbrainz.org/ws/2/";

/// What a disc lookup asks to be included: each release's credits, its
/// album, and its tracks' recordings.
pub const DISC_INCLUDES: &str = "artist-credits+release-groups+recordings";

/// MusicBrainz, and a request a second, as it asks of a client.
const DESCRIPTION: Description = Description {
    key: "musicbrainz",
    name: "MusicBrainz",
    pace: Duration::from_secs(1),
    concurrency: 1,
};

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The most a reply may hold. One about a disc, with every release that
/// holds it and their recordings, is far smaller; a larger one is not
/// kept.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// The most releases MusicBrainz returns per page of a disc ID lookup:
/// `/ws/2/discid/` defaults to and caps `limit` at 25.
const PAGE_LIMIT: usize = 25;

/// The most pages one disc lookup may fetch before giving up.
const MAX_PAGES: usize = 100;

/// MusicBrainz's async HTTP client, driven on the caller's Tokio runtime.
#[derive(Debug)]
pub struct MusicBrainz {
    client: reqwest::Client,
    base_url: String,
    limiter: Limiter,
    stopped: tokio::sync::watch::Sender<bool>,
}

impl MusicBrainz {
    /// Builds the client. Nothing is sent. `test_url` sends every request
    /// to a loopback address instead, with no pause between them; any
    /// other address is refused.
    pub fn new(test_url: Option<&str>) -> Result<Self, Error> {
        let (base_url, pace) = match test_url {
            None => (BASE_URL.to_owned(), DESCRIPTION.pace),
            Some(url) => (loopback(url)?, Duration::ZERO),
        };
        // One request is one request: no redirect is followed and nothing is
        // sent again behind the pacing's back. A test's loopback address
        // takes no proxy.
        let mut builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if test_url.is_some() {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|error| Error::source(format!("cannot make MusicBrainz's client: {error}")))?;
        Ok(Self {
            client,
            base_url,
            limiter: Limiter::new(pace, DESCRIPTION.concurrency),
            stopped: tokio::sync::watch::Sender::new(false),
        })
    }
}

/// A test's address, if it is plain HTTP to a loopback host with no
/// credentials in it, ending in `/`.
fn loopback(url: &str) -> Result<String, Error> {
    let refused = || Error::source("a test address must be plain HTTP on loopback");
    let parsed = reqwest::Url::parse(url).map_err(|_| refused())?;
    let on_loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    };
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !on_loopback
    {
        return Err(refused());
    }
    let mut url = parsed.to_string();
    if !url.ends_with('/') {
        url.push('/');
    }
    Ok(url)
}

/// Whether text is a disc ID: 28 characters of MusicBrainz's alphabet.
fn is_disc_id(text: &str) -> bool {
    text.len() == 28
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Whether text is a MusicBrainz ID: a UUID in its usual form.
fn is_mbid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

impl Catalogue for MusicBrainz {
    fn description(&self) -> &'static Description {
        &DESCRIPTION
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
        Box::pin(self.ask_disc(question, priority))
    }

    fn credits(&self) -> Option<&dyn CreditSource> {
        Some(self)
    }

    fn stop(&self) {
        self.stopped.send_replace(true);
    }
}

impl CreditSource for MusicBrainz {
    fn credit_description(&self) -> &'static CreditDescription {
        &release::CREDITS
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        Box::pin(self.ask_release(release, priority))
    }
}

impl MusicBrainz {
    fn disc_url(&self, question: &Question, offset: usize) -> String {
        // CD stubs are left out: they are not releases. MusicBrainz defaults
        // to `limit=25` and `offset=0` on `/ws/2/discid/`.
        let mut url = format!(
            "{}discid/{}?inc={}&cdstubs=no&fmt=json",
            self.base_url, question.key, question.includes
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
        let mut place = self.limiter.join(priority);
        let first = self
            .fetch_paced(&mut place, &self.disc_url(question, 0), MAX_REPLY_BYTES)
            .await?;
        if first.status != 200 {
            return Ok(first);
        }
        let disc_id = question.key.clone();
        let (first, paged) = tokio::task::spawn_blocking(move || start_paging(first, &disc_id))
            .await
            .map_err(|_| Error::source("MusicBrainz reply task stopped"))?;
        let Some(mut state) = paged else {
            return Ok(first);
        };
        let mut fetched_bytes = first.body.len();
        for page in 1..MAX_PAGES {
            let budget = MAX_REPLY_BYTES.saturating_sub(fetched_bytes);
            let next = self
                .fetch_paced(&mut place, &self.disc_url(question, state.offset), budget)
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
                // No request follows, so those waiting need not wait for this.
                drop(place);
                return encode_merged(state.merged).await;
            }
        }
        Err(Error::source("MusicBrainz returned too many pages"))
    }

    async fn ask_release(
        &self,
        release: &ExternalId,
        priority: Priority,
    ) -> Result<Option<ReleaseCredits>, Error> {
        if release.scheme != release::RELEASE || !is_mbid(&release.value) {
            return Err(Error::source(
                "MusicBrainz is asked for credits only by a release ID",
            ));
        }
        let url = format!(
            "{}release/{}?inc={RELEASE_INCLUDES}&fmt=json",
            self.base_url, release.value
        );
        let reply = self
            .fetch_paced(&mut self.limiter.join(priority), &url, MAX_REPLY_BYTES)
            .await?;
        if reply.status == 404 {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || read_release(&reply.body))
            .await
            .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
            .map(Some)
    }

    async fn fetch_paced(
        &self,
        place: &mut Place<'_>,
        url: &str,
        max_bytes: usize,
    ) -> Result<Reply, Error> {
        let mut stopped = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => {
                Err(Error::source("MusicBrainz lookup stopped"))
            }
            result = async {
                // The turn is held until the reply is in, and a busy reply
                // holds every later request back before the turn is given up.
                let turn = place.turn().await;
                let result = self.fetch(url, max_bytes).await;
                if let Err(error) = &result
                    && let Some(delay) = error.retry_after()
                {
                    turn.cool_down(delay);
                }
                result
            } => result,
        }
    }

    async fn fetch(&self, url: &str, max_bytes: usize) -> Result<Reply, Error> {
        let mut response = self
            .client
            .get(url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| {
                let what = if error.is_timeout() {
                    "did not answer in time"
                } else {
                    "could not be reached"
                };
                Error::source(format!("MusicBrainz {what}"))
            })?;
        let status = response.status().as_u16();
        match status {
            200 | 404 => {}
            503 | 429 => {
                return Err(Error::busy(
                    format!("MusicBrainz is busy ({status}): ask again later"),
                    retry_after(response.headers()),
                ));
            }
            400..=499 => {
                return Err(Error::source(format!(
                    "MusicBrainz will not take this request ({status})"
                )));
            }
            _ => {
                return Err(Error::source(format!("MusicBrainz failed ({status})")));
            }
        }
        // Only JSON is a reply: a page from something between here and
        // MusicBrainz is a failure.
        let json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"));
        if !json {
            return Err(Error::source(format!(
                "MusicBrainz's reply ({status}) was not JSON"
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::source("MusicBrainz's reply was cut off"))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(Error::source("MusicBrainz's reply was too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8(bytes)
            .map_err(|_| Error::source("MusicBrainz's reply was not UTF-8"))?;
        Ok(Reply { status, body })
    }
}

/// How long a busy reply asks to be left alone: `Retry-After` in seconds,
/// or as a date, which is read against the reply's own `Date`, or this
/// machine's clock when it has none that can be read. Anything else is no
/// advice, and nor is a wait of more seconds than 32 bits hold.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let text = |name: HeaderName| headers.get(name)?.to_str().ok();
    let advice = text(RETRY_AFTER)?;
    if advice.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds = advice.parse::<u32>().ok()?;
        return Some(Duration::from_secs(seconds.into()));
    }
    let until = httpdate::parse_http_date(advice).ok()?;
    let replied = text(DATE)
        .and_then(|date| httpdate::parse_http_date(date).ok())
        .unwrap_or_else(SystemTime::now);
    let delay = until.duration_since(replied).unwrap_or_default();
    (delay.as_secs() <= u32::MAX.into()).then_some(delay)
}

struct PageState {
    merged: Value,
    seen_ids: HashSet<String>,
    offset: usize,
}

fn start_paging(first: Reply, disc_id: &str) -> (Reply, Option<PageState>) {
    let Ok(merged) = serde_json::from_str::<Value>(&first.body) else {
        return (first, None);
    };
    if merged.get("id").and_then(Value::as_str) != Some(disc_id) {
        return (first, None);
    }
    let Some(releases) = merged.get("releases").and_then(Value::as_array) else {
        return (first, None);
    };
    if releases.len() < PAGE_LIMIT {
        return (first, None);
    }
    let offset = releases.len();
    let seen_ids = releases
        .iter()
        .filter_map(|release| release.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    (
        first,
        Some(PageState {
            merged,
            seen_ids,
            offset,
        }),
    )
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
        let catalogue = std::sync::Arc::new(MusicBrainz::new(Some(&url)).unwrap());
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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let failed = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(failed.to_string(), "MusicBrainz's reply was too large");
    }

    #[tokio::test]
    async fn no_such_disc_is_a_reply_and_a_busy_service_is_a_failure() {
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 404, r#"{"error":"Not Found"}"#);
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
    async fn only_a_disc_id_is_sent_and_only_to_loopback_in_a_test() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
        for url in [
            "https://example.com/ws/2/",
            "http://127.0.0.1:@example.com/ws/2/",
            "http://localhost:1@example.com/ws/2/",
            "http://user:secret@127.0.0.1:9/ws/2/",
            "https://127.0.0.1:9/ws/2/",
        ] {
            assert!(MusicBrainz::new(Some(url)).is_err(), "{url}");
        }
        assert_eq!(
            loopback("http://[::1]:9/ws/2").unwrap(),
            "http://[::1]:9/ws/2/"
        );
    }

    pub(crate) fn disc_page(disc_id: &str, range: std::ops::Range<usize>) -> String {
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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz returned a repeated release");

        // A service that ignores `offset` and repeats page 0 fails instead of looping.
        let stuck = FakeMusicBrainz::start();
        stuck.reply(DISC, 200, &disc_page(DISC, 0..25));
        let musicbrainz = MusicBrainz::new(Some(&stuck.base_url())).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz returned a repeated release");
    }

    #[tokio::test]
    async fn disc_lookup_fails_whole_request_when_follow_up_page_fails() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page(DISC, 0, 200, &disc_page(DISC, 0..25));
        fake.reply_page(DISC, 25, 503, "slow down");
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "MusicBrainz is busy (503): ask again later"
        );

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
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
        let musicbrainz = MusicBrainz::new(Some(&oversized.base_url())).unwrap();
        let err = lookup(&musicbrainz).await.unwrap_err();
        assert_eq!(err.to_string(), "MusicBrainz's reply was too large");
    }

    #[test]
    fn retry_after_is_read_as_seconds_or_a_date() {
        let read = |headers: &[(HeaderName, &'static str)]| {
            let headers = headers
                .iter()
                .map(|(name, value)| (name.clone(), value.parse().unwrap()))
                .collect();
            retry_after(&headers).map(|delay| delay.as_secs())
        };
        let now = (DATE, "Wed, 04 Mar 2026 10:00:00 GMT");
        let dated = |date| read(&[now.clone(), (RETRY_AFTER, date)]);
        assert_eq!(read(&[(RETRY_AFTER, "120")]), Some(120));
        assert_eq!(read(&[(RETRY_AFTER, "0")]), Some(0));
        assert_eq!(dated("Wed, 04 Mar 2026 10:02:00 GMT"), Some(120));
        // A date that has passed asks for no wait.
        assert_eq!(dated("Wed, 04 Mar 2026 09:00:00 GMT"), Some(0));
        // With no date of its own to compare, the reply came now.
        let undated = read(&[(RETRY_AFTER, "Fri, 01 Jan 2100 00:00:00 GMT")]);
        assert!(undated.unwrap() > 365 * 24 * 60 * 60);

        assert_eq!(read(std::slice::from_ref(&now)), None);
        for refused in [
            "",
            "soon",
            "-1",
            "+3600",
            "1.5",
            "4294967296",
            "Wed, 04 Mar",
            "Fri, 01 Jan 9999 00:00:00 GMT",
        ] {
            assert_eq!(dated(refused), None, "{refused}");
        }
    }
}
