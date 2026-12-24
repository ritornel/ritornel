//! The client a plugin asks a web service through. Every request goes
//! through one limiter, which keeps to the service's limits, and to the
//! service alone. One that it refuses for now is sent again on a later turn,
//! a few times at most.

mod limiter;

use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::MultiGzDecoder;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, DATE, HeaderMap,
    HeaderName, HeaderValue, RETRY_AFTER,
};
use tokio::sync::watch;
use tokio::time::Instant;

use self::limiter::{Limiter, Place, Turn};
use crate::{Description, Error, Priority, Reply};

/// The User-Agent every request carries: the program, its version and where
/// to learn about it, and nothing about who runs it.
pub const USER_AGENT: &str = concat!(
    "Ritornel/",
    env!("CARGO_PKG_VERSION"),
    " ( https://ritornel.app )"
);

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How often one request is sent at most while the service is busy.
const BUSY_ATTEMPTS: usize = 5;

/// How often it is when the service fails or does not answer in time.
const FAILED_ATTEMPTS: usize = 2;

/// How long a listener's request waits at most before it is sent.
const LISTENER_WAITS: Duration = Duration::from_secs(20);

/// The most that chance adds to a wait.
const JITTER: Duration = Duration::from_millis(500);

/// What a service calls the number of requests it takes before its limit is
/// reached: MusicBrainz and Discogs.
const REMAINING: [&str; 2] = ["x-ratelimit-remaining", "x-discogs-ratelimit-remaining"];

/// Why a request has no reply.
enum Failure {
    /// Sending it again would change nothing.
    Final(Error),
    /// It may have one later.
    Retryable {
        message: String,
        /// How often it is worth sending in all.
        attempts: usize,
        /// How long the service asks to be left alone first, if it says.
        advice: Option<Duration>,
    },
}

/// An async HTTP client of one web service, driven on the caller's Tokio
/// runtime. `Debug` does not show its credential.
#[derive(Debug)]
pub struct Client {
    /// The service's name, for errors.
    name: &'static str,
    http: reqwest::Client,
    base_url: String,
    limiter: Limiter,
    stopped: watch::Sender<bool>,
}

impl Client {
    /// The client of the service described, within its limits. Nothing is
    /// sent. `base_url` ends in `/`, and every request goes below it.
    /// `authorization` is the header of that name, for a service that needs
    /// one.
    pub fn new(
        description: &Description,
        base_url: &str,
        authorization: Option<&str>,
    ) -> Result<Self, Error> {
        Self::build(description, base_url.to_owned(), authorization, JITTER)
    }

    /// The same for a test, which has a fake service at a loopback address.
    /// Any other address is refused. Chance adds nothing to its waits.
    pub fn on_loopback(
        description: &Description,
        url: &str,
        authorization: Option<&str>,
    ) -> Result<Self, Error> {
        Self::build(description, loopback(url)?, authorization, Duration::ZERO)
    }

    fn build(
        description: &Description,
        base_url: String,
        authorization: Option<&str>,
        jitter: Duration,
    ) -> Result<Self, Error> {
        let Description {
            name,
            pace,
            concurrency,
            backoff,
            ..
        } = *description;
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        if let Some(authorization) = authorization {
            let mut value = HeaderValue::from_str(authorization)
                .map_err(|_| Error::source(format!("{name}'s credential cannot be sent")))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let mut http = reqwest::Client::builder();
        // A loopback address takes no proxy.
        if loopback(&base_url).is_ok() {
            http = http.no_proxy();
        }
        // One request is one request: no redirect is followed, so nothing
        // goes to another host, and nothing is sent again behind the
        // limiter's back.
        let http = http
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|error| Error::source(format!("cannot make {name}'s client: {error}")))?;
        Ok(Self {
            name,
            http,
            base_url,
            limiter: Limiter::new(pace, concurrency, backoff, jitter),
            stopped: watch::Sender::new(false),
        })
    }

    /// Queues a lookup, which keeps its place for as many requests as it
    /// sends.
    pub fn join(&self, priority: Priority) -> Lookup<'_> {
        Lookup {
            client: self,
            place: self.limiter.join(priority),
        }
    }

    /// Interrupts the requests under way and refuses those to come.
    pub fn stop(&self) {
        self.stopped.send_replace(true);
    }

    fn failed(&self, what: &str) -> Error {
        Error::source(format!("{} {what}", self.name))
    }

    /// Asks until there is a reply, the attempts are spent, or a listener
    /// would wait too long. Each attempt takes a turn of its own, behind the
    /// others of its priority that wait already.
    async fn ask(
        &self,
        place: &mut Place<'_>,
        path: &str,
        max_bytes: usize,
    ) -> Result<Reply, Error> {
        let latest = match place.priority() {
            Priority::Interactive => Some(Instant::now() + LISTENER_WAITS),
            Priority::Background => None,
        };
        let mut why = format!("{} is busy: ask again later", self.name);
        let mut sent = 0;
        while let Some(turn) = place.turn(latest).await {
            sent += 1;
            // The turn is held until the reply is in, and a refusal holds
            // every later request back before the turn is given up.
            match self.fetch(&turn, path, max_bytes).await {
                Ok(reply) => {
                    turn.answered();
                    return Ok(reply);
                }
                Err(Failure::Final(error)) => return Err(error),
                Err(Failure::Retryable {
                    message,
                    attempts,
                    advice,
                }) => {
                    turn.refused(advice);
                    why = message;
                    if sent >= attempts {
                        break;
                    }
                }
            }
        }
        let rest = Some(self.limiter.rests()).filter(|rest| !rest.is_zero());
        Err(Error::busy(why, rest))
    }

    /// Sends one request on this turn.
    async fn fetch(
        &self,
        turn: &Turn<'_, '_>,
        path: &str,
        max_bytes: usize,
    ) -> Result<Reply, Failure> {
        // A build for tests sends nothing beyond this machine, whatever
        // address it was given.
        #[cfg(any(test, feature = "fake"))]
        if loopback(&self.base_url).is_err() {
            return Err(Failure::Final(self.failed("is not asked by a test build")));
        }
        let url = format!("{}{path}", self.base_url);
        let no_reply = |error: &reqwest::Error, otherwise: &str| {
            if !error.is_timeout() {
                return Failure::Final(self.failed(otherwise));
            }
            Failure::Retryable {
                message: format!("{} did not answer in time", self.name),
                attempts: FAILED_ATTEMPTS,
                advice: None,
            }
        };
        let sent = self.http.get(url).send().await;
        let mut response = sent.map_err(|error| no_reply(&error, "could not be reached"))?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let advice = advice(headers);
        // Before the body is read: that may fail, or never end.
        if none_remain(headers) {
            turn.spent(advice);
        }
        match status {
            200 | 404 => {}
            503 | 429 => {
                let limit = limit(headers);
                return Err(Failure::Retryable {
                    message: format!("{} is busy ({status}{limit}): ask again later", self.name),
                    attempts: BUSY_ATTEMPTS,
                    advice,
                });
            }
            500 | 502 | 504 => {
                return Err(Failure::Retryable {
                    message: format!("{} failed ({status})", self.name),
                    attempts: FAILED_ATTEMPTS,
                    advice,
                });
            }
            400..=499 => {
                let what = format!("will not take this request ({status})");
                return Err(Failure::Final(self.failed(&what)));
            }
            _ => return Err(Failure::Final(self.failed(&format!("failed ({status})")))),
        }
        // Only JSON is a reply: a page from something between here and the
        // service is a failure.
        let json = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"));
        let name = self.name;
        let unusable = |what: &str| Failure::Final(Error::source(format!("{name}'s reply {what}")));
        if !json {
            return Err(unusable(&format!("({status}) was not JSON")));
        }
        let gzip = gzipped(headers)
            .ok_or_else(|| unusable("was in an encoding that it was not asked for"))?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| no_reply(&error, "cut its reply off"))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(unusable("was too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if gzip {
            // One byte more than allowed is enough to tell.
            let most = (max_bytes as u64).saturating_add(1);
            let mut plain = Vec::new();
            MultiGzDecoder::new(bytes.as_slice())
                .take(most)
                .read_to_end(&mut plain)
                .map_err(|_| unusable("could not be decompressed"))?;
            if plain.len() > max_bytes {
                return Err(unusable("was too large"));
            }
            bytes = plain;
        }
        let body = String::from_utf8(bytes).map_err(|_| unusable("was not UTF-8"))?;
        Ok(Reply { status, body })
    }
}

/// A lookup queued with one client, for one request or several.
#[derive(Debug)]
pub struct Lookup<'a> {
    client: &'a Client,
    place: Place<'a>,
}

impl Lookup<'_> {
    /// Sends one request on this lookup's next turn and returns the reply:
    /// JSON, with status 200 or 404, of `max_bytes` at most, as it is sent
    /// and once it is decompressed.
    ///
    /// A service that is busy (429 or 503) holds every later request back for
    /// as long as it asks, or longer each time if it does not say, and never
    /// for more than five minutes. The request is then sent again, 5 times in
    /// all at most. One that the service fails to answer (500, 502, 504 or no
    /// reply in time) is sent twice, after a rest of the same kind. Anything
    /// else is a failure at once. A listener's request never starts later
    /// than 20 seconds after it was asked for, whatever it waited for.
    pub async fn get(&mut self, path: &str, max_bytes: usize) -> Result<Reply, Error> {
        let Self { client, place } = self;
        let mut stopped = client.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => {
                Err(client.failed("lookup stopped"))
            }
            result = client.ask(place, path, max_bytes) => result,
        }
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

/// How long a reply asks for the service to be left alone, if it says: in
/// `Retry-After`, as seconds or a date, or else in the headers that
/// MusicBrainz has beside it, the seconds until its limit resets or the time
/// when it does. A time is read against the reply's own `Date`, or this
/// machine's clock when it has none that can be read. No time at all is no
/// advice, so a `Retry-After` of 0 leaves it to the headers after it.
fn advice(headers: &HeaderMap) -> Option<Duration> {
    let text = |name: HeaderName| headers.get(name)?.to_str().ok();
    let number = |text: &str| text.parse::<u64>().ok().map(Duration::from_secs);
    let replied = || {
        text(DATE)
            .and_then(|date| httpdate::parse_http_date(date).ok())
            .unwrap_or_else(SystemTime::now)
    };
    let until = |time: SystemTime| time.duration_since(replied()).ok();
    let in_reply = [
        text(RETRY_AFTER)
            .and_then(|wait| number(wait).or_else(|| until(httpdate::parse_http_date(wait).ok()?))),
        text(HeaderName::from_static("x-ratelimit-reset-in")).and_then(number),
        text(HeaderName::from_static("x-ratelimit-reset"))
            .and_then(number)
            .and_then(|since| until(UNIX_EPOCH.checked_add(since)?)),
    ];
    let mut waits = in_reply.into_iter().flatten();
    waits.find(|wait| !wait.is_zero())
}

/// Whether a reply is in gzip or as it is, or `None` if it is in anything
/// else or in more than one encoding.
fn gzipped(headers: &HeaderMap) -> Option<bool> {
    let mut codings = headers.get_all(CONTENT_ENCODING).iter();
    match (codings.next().map(HeaderValue::as_bytes), codings.next()) {
        (None, _) => Some(false),
        (Some(coding), None) if coding.eq_ignore_ascii_case(b"identity") => Some(false),
        (Some(coding), None) if matches!(&coding.to_ascii_lowercase()[..], b"gzip" | b"x-gzip") => {
            Some(true)
        }
        _ => None,
    }
}

/// Whether a reply says that the service takes no more requests for now.
fn none_remain(headers: &HeaderMap) -> bool {
    let values = REMAINING.iter().flat_map(|name| headers.get_all(*name));
    values
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|left| left.trim().parse() == Ok(0_u64))
}

/// Whose limit was reached, in words of our own, where MusicBrainz names one
/// that is known.
fn limit(headers: &HeaderMap) -> &'static str {
    match headers.get("x-ratelimit-zone").map(HeaderValue::as_bytes) {
        Some(b"per-ip") => ", too many requests from this address",
        Some(b"global") => ", too many requests from everybody",
        Some(b"search") => ", too many searches",
        _ => "",
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "each test has a runtime")]
mod tests {
    use super::*;
    use crate::fake::Fake;

    const TIN_WEATHER: Description = Description {
        key: "tin-weather",
        name: "Tin Weather",
        pace: Duration::ZERO,
        concurrency: 1,
        backoff: &[],
    };

    fn fake() -> Fake {
        Fake::start("/api/", |path| vec![path.to_owned()])
    }

    async fn get(client: &Client, path: &str) -> Result<Reply, Error> {
        client.join(Priority::Interactive).get(path, 1024).await
    }

    #[tokio::test]
    async fn credential_is_sent_and_never_shown() {
        let fake = fake();
        let secret = Some("Token SENTINEL");
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), secret).unwrap();
        fake.reply("busy".to_owned(), 503, &[], "");
        let failed = get(&client, "busy").await.unwrap_err();
        get(&client, "nothing").await.unwrap();
        for seen in fake.seen() {
            assert_eq!(seen.authorization, "Token SENTINEL");
            assert_eq!(seen.user_agent, USER_AGENT);
        }
        for shown in [format!("{client:?}"), format!("{failed:?} {failed}")] {
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }

        let broken = Client::new(&TIN_WEATHER, "http://127.0.0.1:9/", Some("SENTINEL\n"));
        assert_eq!(
            broken.unwrap_err().to_string(),
            "Tin Weather's credential cannot be sent"
        );
    }

    #[tokio::test]
    async fn fake_does_not_show_what_it_was_sent() {
        let fake = fake();
        let secret = Some("Token SENTINEL");
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), secret).unwrap();
        get(&client, "nothing").await.unwrap();
        let seen = fake.seen();
        for shown in [format!("{fake:?}"), format!("{seen:?}")] {
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
        assert!(format!("{seen:?}").contains("/api/nothing"));
    }

    #[tokio::test]
    async fn reply_is_no_larger_than_allowed() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let json = [("Content-Type", "application/json")];
        for (path, bytes) in [("most", 1024), ("over", 1025)] {
            fake.reply(path.to_owned(), 200, &json, "1".repeat(bytes));
        }
        assert_eq!(get(&client, "most").await.unwrap().body.len(), 1024);
        let failed = get(&client, "over").await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather's reply was too large");
    }

    #[tokio::test]
    async fn redirect_is_a_failure_and_is_not_followed() {
        let (fake, elsewhere) = (fake(), fake());
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        let there = format!("{}there", elsewhere.base_url());
        fake.reply("moved".to_owned(), 302, &[("Location", &there)], "");
        let failed = get(&client, "moved").await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather failed (302)");
        assert!(elsewhere.seen().is_empty());
        assert_eq!(fake.seen().len(), 1);
    }

    #[test]
    fn test_address_is_plain_http_on_loopback() {
        for url in [
            "https://example.com/api/",
            "http://127.0.0.1:@example.com/api/",
            "http://localhost:1@example.com/api/",
            "http://user:secret@127.0.0.1:9/api/",
            "https://127.0.0.1:9/api/",
        ] {
            assert!(
                Client::on_loopback(&TIN_WEATHER, url, None).is_err(),
                "{url}"
            );
        }
        let six = Client::on_loopback(&TIN_WEATHER, "http://[::1]:9/api", None);
        assert_eq!(six.unwrap().base_url, "http://[::1]:9/api/");
    }

    #[tokio::test]
    async fn test_build_sends_nothing_beyond_loopback() {
        for url in [
            "https://mirror.example/ws/2/",
            "http://mirror.example/ws/2/",
            "http://192.0.2.1/",
            "http://localhost.mirror.example/",
        ] {
            let client = Client::new(&TIN_WEATHER, url, None).unwrap();
            let failed = get(&client, "nothing").await.unwrap_err();
            assert_eq!(
                failed.to_string(),
                "Tin Weather is not asked by a test build",
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn refusal_says_its_status_and_whose_limit_it_was() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        for (status, zone, expected) in [
            (503, None, "Tin Weather is busy (503): ask again later"),
            (429, None, "Tin Weather is busy (429): ask again later"),
            (
                503,
                Some("per-ip"),
                "Tin Weather is busy (503, too many requests from this address): ask again later",
            ),
            (
                503,
                Some("global"),
                "Tin Weather is busy (503, too many requests from everybody): ask again later",
            ),
            (
                503,
                Some("search"),
                "Tin Weather is busy (503, too many searches): ask again later",
            ),
            // Nothing that the reply says is repeated, or taken for one that
            // it is only like.
            (
                503,
                Some("SENTINEL"),
                "Tin Weather is busy (503): ask again later",
            ),
            (
                503,
                Some("global-search"),
                "Tin Weather is busy (503): ask again later",
            ),
        ] {
            let zone = zone.map(|zone| ("X-RateLimit-Zone", zone));
            fake.reply("busy".to_owned(), status, zone.as_slice(), "SENTINEL");
            let failed = get(&client, "busy").await.unwrap_err();
            assert_eq!(failed.to_string(), expected);
            // It does not rest, so there is no time to give.
            assert_eq!(failed.retry_after(), None);
        }
    }

    /// 1,024 and 1,025 of the digit 1, compressed: `gzip -9n`.
    const MOST: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x33, 0x34, 0x1c, 0x05, 0xa3,
        0x60, 0x14, 0x8c, 0x54, 0x00, 0x00, 0xcf, 0xfd, 0xe9, 0xb9, 0x00, 0x04, 0x00, 0x00,
    ];
    const OVER: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x33, 0x34, 0x1c, 0x05, 0xa3,
        0x60, 0x14, 0x8c, 0x58, 0x00, 0x00, 0x6b, 0xd9, 0xbe, 0x88, 0x01, 0x04, 0x00, 0x00,
    ];

    #[tokio::test]
    async fn compressed_reply_is_no_larger_than_allowed_once_it_is_not() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let headers = [
            ("Content-Type", "application/json"),
            ("Content-Encoding", "gzip"),
        ];
        fake.reply("most".to_owned(), 200, &headers, MOST);
        fake.reply("over".to_owned(), 200, &headers, OVER);
        assert_eq!(get(&client, "most").await.unwrap().body, "1".repeat(1024));
        assert_eq!(fake.seen()[0].accept_encoding, "gzip");
        let failed = get(&client, "over").await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather's reply was too large");
    }

    /// 1 as a member of its own: `printf 1 | gzip -9n`.
    const ONE: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x33, 0x04, 0x00, 0xb7, 0xef,
        0xdc, 0x83, 0x01, 0x00, 0x00, 0x00,
    ];

    /// A member with nothing in it: `printf '' | gzip -9n`.
    const NOTHING: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x03, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// What becomes of a reply with these `Content-Encoding` fields.
    async fn encoded(status: u16, codings: &[&str], body: &[u8]) -> Result<Reply, Error> {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let mut headers = vec![("Content-Type", "application/json")];
        headers.extend(codings.iter().map(|coding| ("Content-Encoding", *coding)));
        fake.reply("encoded".to_owned(), status, &headers, body);
        get(&client, "encoded").await
    }

    #[tokio::test]
    async fn reply_is_plain_or_in_gzip_once() {
        for (codings, body) in [
            (&[][..], &b"1"[..]),
            (&["identity"], b"1"),
            (&["gzip"], ONE),
            (&["GZip"], ONE),
            (&["x-gzip"], ONE),
        ] {
            let reply = encoded(200, codings, body).await.unwrap();
            assert_eq!(reply.body, "1", "{codings:?}");
        }
        let not_found = encoded(404, &["gzip"], ONE).await.unwrap();
        assert_eq!((not_found.status, not_found.body.as_str()), (404, "1"));
    }

    #[tokio::test]
    async fn reply_in_another_encoding_is_a_failure() {
        for (codings, body) in [
            (&["br"][..], &b"1"[..]),
            (&["deflate"], b"1"),
            (&["SENTINEL"], b"1"),
            (&["identity", "br"], b"1"),
            (&["gzip", "br"], ONE),
            (&["br", "gzip"], ONE),
            (&["gzip, br"], ONE),
            (&["gzip", "gzip"], ONE),
            (&["gzip, identity"], ONE),
        ] {
            let failed = encoded(200, codings, body).await.unwrap_err();
            assert_eq!(
                failed.to_string(),
                "Tin Weather's reply was in an encoding that it was not asked for",
                "{codings:?}"
            );
        }
    }

    #[tokio::test]
    async fn compressed_reply_is_no_larger_than_allowed_as_it_is_sent() {
        let padded = |nothings| [ONE, &NOTHING.repeat(nothings)].concat();
        let (most, over) = (padded(50), padded(51));
        assert_eq!((most.len(), over.len()), (1021, 1041));
        assert_eq!(encoded(200, &["gzip"], &most).await.unwrap().body, "1");
        let failed = encoded(200, &["gzip"], &over).await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather's reply was too large");
    }

    #[tokio::test]
    async fn compressed_reply_is_read_to_its_end() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let headers = [
            ("Content-Type", "application/json"),
            ("Content-Encoding", "gzip"),
        ];
        fake.reply("two".to_owned(), 200, &headers, [ONE, ONE].concat());
        assert_eq!(get(&client, "two").await.unwrap().body, "11");
        for (path, body, why) in [
            ("over", [MOST, ONE].concat(), "was too large"),
            (
                "more",
                [ONE, b"SENTINEL"].concat(),
                "could not be decompressed",
            ),
            ("less", ONE[..20].to_vec(), "could not be decompressed"),
        ] {
            fake.reply(path.to_owned(), 200, &headers, body);
            let failed = get(&client, path).await.unwrap_err();
            assert_eq!(failed.to_string(), format!("Tin Weather's reply {why}"));
        }
    }

    #[test]
    fn advice_is_read_from_what_the_reply_has() {
        let read = |headers: &[(&'static str, &'static str)]| {
            let headers = headers.iter().map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            });
            advice(&headers.collect()).map(|wait| wait.as_secs())
        };
        let now = ("date", "Wed, 04 Mar 2026 10:00:00 GMT");
        let retry = |after| read(&[now, ("retry-after", after)]);
        assert_eq!(read(&[("retry-after", "120")]), Some(120));
        assert_eq!(retry("Wed, 04 Mar 2026 10:02:00 GMT"), Some(120));
        // With no date of its own to compare, the reply came now.
        let undated = read(&[("retry-after", "Fri, 01 Jan 2100 00:00:00 GMT")]);
        assert!(undated.unwrap() > 365 * 24 * 60 * 60);
        // No time at all, one that has passed, and what cannot be read.
        for none in [
            "0",
            "",
            "soon",
            "-1",
            "1.5",
            "99999999999999999999",
            "Wed, 04 Mar",
            "Wed, 04 Mar 2026 10:00:00 GMT",
            "Wed, 04 Mar 2026 09:00:00 GMT",
        ] {
            assert_eq!(retry(none), None, "{none}");
            // Then the other headers say, the first of them first.
            let reset_in = ("x-ratelimit-reset-in", "7");
            let reset = ("x-ratelimit-reset", "1772618409");
            let after = ("retry-after", none);
            assert_eq!(read(&[now, after, reset, reset_in]), Some(7), "{none}");
            assert_eq!(read(&[now, after, reset]), Some(9), "{none}");
        }
        assert_eq!(
            read(&[("retry-after", "5"), ("x-ratelimit-reset-in", "7")]),
            Some(5)
        );
        for none in [
            "1772618400",
            "1772618399",
            "0",
            "99999999999999999999",
            "soon",
        ] {
            assert_eq!(read(&[now, ("x-ratelimit-reset", none)]), None, "{none}");
        }
        assert_eq!(read(&[now]), None);
    }
}
