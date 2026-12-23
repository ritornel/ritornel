//! The client a plugin asks a web service through. Every request goes
//! through one limiter, which keeps to the service's limits, and each is
//! sent once, to the service alone.

mod limiter;

use std::time::{Duration, SystemTime};

use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, DATE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER,
};
use tokio::sync::watch;

use self::limiter::{Limiter, Place};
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
        Self::build(
            description,
            base_url.to_owned(),
            authorization,
            reqwest::Client::builder(),
        )
    }

    /// The same for a test, which has a fake service at a loopback address.
    /// Any other address is refused.
    pub fn on_loopback(
        description: &Description,
        url: &str,
        authorization: Option<&str>,
    ) -> Result<Self, Error> {
        // A loopback address takes no proxy.
        let http = reqwest::Client::builder().no_proxy();
        Self::build(description, loopback(url)?, authorization, http)
    }

    fn build(
        description: &Description,
        base_url: String,
        authorization: Option<&str>,
        http: reqwest::ClientBuilder,
    ) -> Result<Self, Error> {
        let name = description.name;
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(authorization) = authorization {
            let mut value = HeaderValue::from_str(authorization)
                .map_err(|_| Error::source(format!("{name}'s credential cannot be sent")))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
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
            limiter: Limiter::new(description.pace, description.concurrency),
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

    async fn fetch(&self, path: &str, max_bytes: usize) -> Result<Reply, Error> {
        let url = format!("{}{path}", self.base_url);
        let mut response = self.http.get(url).send().await.map_err(|error| {
            self.failed(if error.is_timeout() {
                "did not answer in time"
            } else {
                "could not be reached"
            })
        })?;
        let status = response.status().as_u16();
        match status {
            200 | 404 => {}
            503 | 429 => {
                return Err(Error::busy(
                    format!("{} is busy ({status}): ask again later", self.name),
                    retry_after(response.headers()),
                ));
            }
            400..=499 => {
                return Err(self.failed(&format!("will not take this request ({status})")));
            }
            _ => return Err(self.failed(&format!("failed ({status})"))),
        }
        // Only JSON is a reply: a page from something between here and the
        // service is a failure.
        let json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"));
        let name = self.name;
        if !json {
            return Err(Error::source(format!(
                "{name}'s reply ({status}) was not JSON"
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::source(format!("{name}'s reply was cut off")))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(Error::source(format!("{name}'s reply was too large")));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8(bytes)
            .map_err(|_| Error::source(format!("{name}'s reply was not UTF-8")))?;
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
    /// JSON, with status 200 or 404, of `max_bytes` at most. Anything else
    /// is a failure, and one from a busy service holds every later request
    /// back for as long as it asks.
    pub async fn get(&mut self, path: &str, max_bytes: usize) -> Result<Reply, Error> {
        let Self { client, place } = self;
        let mut stopped = client.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => {
                Err(client.failed("lookup stopped"))
            }
            result = async {
                // The turn is held until the reply is in, and a busy reply
                // holds every later request back before the turn is given up.
                let turn = place.turn().await;
                let result = client.fetch(path, max_bytes).await;
                if let Err(error) = &result
                    && let Some(delay) = error.retry_after()
                {
                    turn.cool_down(delay);
                }
                result
            } => result,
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
            fake.reply(path.to_owned(), 200, &json, &"1".repeat(bytes));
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
