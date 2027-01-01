//! The client a plugin asks a web service through. Every request goes
//! through one gate, which keeps to the service's limits, and to the
//! service alone or the hosts that it is known to use. One that it refuses for
//! now is sent again on a later turn, a few times at most.

mod gate;
mod picture;

use std::fmt;
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::MultiGzDecoder;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, DATE, HeaderMap,
    HeaderName, HeaderValue, LOCATION, RETRY_AFTER,
};
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

pub use self::gate::{Active, Control, Gate};
use self::gate::{Place, Turn, Zone};
use crate::{Description, Download, Error, LISTENER_WAITS, Priority, Reply};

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

/// How many redirects one request follows.
const MOST_HOPS: usize = 4;

/// The most bytes a picture may have.
const MOST_PICTURE_BYTES: usize = 20 * 1024 * 1024;

/// The most that chance adds to a wait.
const JITTER: Duration = Duration::from_millis(500);

/// What a service calls the number of requests it takes before its limit is
/// reached: MusicBrainz and Discogs.
const REMAINING: [&str; 2] = ["x-ratelimit-remaining", "x-discogs-ratelimit-remaining"];

/// What becomes of a request to any host but this machine in a build for
/// tests. `scripts/check-shipped-server.py` looks for the start of its name,
/// so that no server ships with it.
#[cfg(any(test, feature = "fake"))]
const REFUSED_BY_TESTS: &str = "is not asked by a test build (RITORNEL_TEST_LOOPBACK_ONLY)";

/// What a service does that others do not. The default is one that answers in
/// JSON, from one address.
#[derive(Debug, Clone, Copy, Default)]
pub struct Habits {
    /// The hosts that hold its pictures, each with every host below it. Its
    /// redirects may lead there. They are asked over HTTPS, and are never sent
    /// its credential.
    pub hosts: &'static [&'static str],
    /// Whether it says that it is busy with a 403.
    pub busy_is_403: bool,
    /// Whether it says that it has nothing with a 404 that is not JSON.
    pub nothing_is_a_page: bool,
    /// Whether it may call its JSON `text/javascript`.
    pub json_as_javascript: bool,
}

/// What a request is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Json,
    Picture,
}

/// What came back: the status, 200 or 404, or 410 for a picture, and the body.
struct Answer {
    status: u16,
    body: Vec<u8>,
}

/// Why a request has no reply.
enum Failure {
    /// Sending it again would change nothing.
    Final(Error),
    /// It may have one later.
    Retryable {
        zone: Zone,
        message: String,
        /// Whether the service asked to be left alone, and did not fail.
        is_busy: bool,
        /// How long the service asks to be left alone first, if it says.
        advice: Option<Duration>,
    },
    /// What it asks for is at this address, which it may go to.
    Moved(Url),
}

/// An async HTTP client of one web service, driven on the caller's Tokio
/// runtime. `Debug` shows neither its credentials nor its address, whose path
/// may hold one.
pub struct Client {
    /// The service's name, for errors.
    name: &'static str,
    http: reqwest::Client,
    /// Ends in `/`.
    base_url: Url,
    /// The headers that say who asks, each marked as sensitive.
    credentials: HeaderMap,
    habits: Habits,
    gate: std::sync::Arc<Gate>,
    stopped: watch::Sender<bool>,
}

impl Client {
    /// The client of the service described, within its limits. Nothing is
    /// sent. Every request goes below `base_url`, whether or not that ends in
    /// `/`.
    /// `authorization` is the header of that name, for a service that needs
    /// one.
    pub fn new(
        description: &Description,
        base_url: &str,
        authorization: Option<&str>,
    ) -> Result<Self, Error> {
        Self::build(description, base_url, authorization, JITTER)
    }

    /// The same for a test, which has a fake service at a loopback address.
    /// Any other address is refused. Chance adds nothing to its waits.
    pub fn on_loopback(
        description: &Description,
        url: &str,
        authorization: Option<&str>,
    ) -> Result<Self, Error> {
        if !Url::parse(url).is_ok_and(|url| on_loopback(&url)) {
            return Err(Error::source(
                "a test address must be plain HTTP on loopback",
            ));
        }
        Self::build(description, url, authorization, Duration::ZERO)
    }

    fn build(
        description: &Description,
        base_url: &str,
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
        let mut base_url = Url::parse(base_url)
            .ok()
            .filter(Url::has_host)
            .ok_or_else(|| Error::source(format!("{name}'s address cannot be asked")))?;
        if !base_url.path().ends_with('/') {
            base_url.set_path(&format!("{}/", base_url.path()));
        }
        let headers = [(ACCEPT_ENCODING, HeaderValue::from_static("gzip"))];
        let mut http = reqwest::Client::builder();
        // A loopback address takes no proxy.
        if on_loopback(&base_url) {
            http = http.no_proxy();
        }
        // One request is one request: no redirect is followed and nothing is
        // sent again behind the gate's back.
        let http = http
            .user_agent(USER_AGENT)
            .default_headers(headers.into_iter().collect())
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|error| Error::source(format!("cannot make {name}'s client: {error}")))?;
        let client = Self {
            name,
            http,
            base_url,
            credentials: HeaderMap::new(),
            habits: Habits::default(),
            gate: std::sync::Arc::new(Gate::new(name, pace, concurrency, backoff, jitter)),
            stopped: watch::Sender::new(false),
        };
        match authorization {
            Some(value) => client.with_credential(AUTHORIZATION.as_str(), value),
            None => Ok(client),
        }
    }

    /// The same client, for a service that takes a credential in this header.
    /// It goes where the authorization goes: to the service itself, and never
    /// with the request for a picture.
    pub fn with_credential(mut self, header: &str, value: &str) -> Result<Self, Error> {
        let name = HeaderName::from_bytes(header.as_bytes()).ok();
        let value = HeaderValue::from_str(value).ok();
        let (name, mut value) = name
            .zip(value)
            .ok_or_else(|| Error::source(format!("{}'s credential cannot be sent", self.name)))?;
        value.set_sensitive(true);
        self.credentials.insert(name, value);
        Ok(self)
    }

    /// The same client, for a service with these habits.
    pub fn with(mut self, habits: Habits) -> Self {
        self.habits = habits;
        self
    }

    /// The quota bucket charged by every request through this client.
    pub fn gate(&self) -> &Gate {
        &self.gate
    }

    /// Use another client's allowance, retaining this client's destination and credentials.
    pub fn sharing(mut self, other: &Self) -> Self {
        self.gate = other.gate.clone();
        self
    }

    /// Report one decoded result to the hub even for a multi-page operation.
    pub fn operation<'a, T: Send + 'a>(
        &'a self,
        work: impl Future<Output = Result<T, Error>> + Send + 'a,
    ) -> crate::BoxFuture<'a, Result<T, Error>> {
        Box::pin(self.gate.operation(&self.stopped, work))
    }

    /// Start a lookup with the given priority.
    pub fn join(&self, priority: Priority) -> Lookup<'_> {
        Lookup {
            client: self,
            place: self.gate.join(priority, Zone::Global),
            allowed: None,
        }
    }

    /// Queues a search, subject to both the service and its search quota.
    pub fn join_search(&self, priority: Priority) -> Lookup<'_> {
        Lookup {
            client: self,
            place: self.gate.join(priority, Zone::Search),
            allowed: None,
        }
    }

    /// Interrupts the requests under way and refuses those to come.
    pub fn stop(&self) {
        self.stopped.send_replace(true);
    }

    /// Why a stopped client sends nothing. It is no failure of what was asked for, which
    /// another client may be asked in its place.
    fn when_stopped(&self) -> Error {
        Error {
            lasting: Some(crate::Lasting::Held { sent: false }),
            ..self.failed("lookup stopped")
        }
    }

    /// The address of a request: `path` below the service's own address, and
    /// nowhere else.
    fn below(&self, path: &str) -> Result<Url, Error> {
        let url = self.base_url.join(path).ok();
        url.filter(|url| url.as_str().starts_with(self.base_url.as_str()))
            .ok_or_else(|| self.failed("has no such address"))
    }

    /// Whether this is one of the hosts that hold the service's pictures. A
    /// service on loopback, as in a test, is its own.
    fn holds_pictures(&self, url: &Url) -> bool {
        if on_loopback(&self.base_url) {
            return is_same_service(url, &self.base_url);
        }
        is_on(url, self.habits.hosts)
    }

    fn failed(&self, what: &str) -> Error {
        Error::source(format!("{} {what}", self.name))
    }

    /// Asks until there is a reply, the attempts are spent, or a listener
    /// would wait too long. Each attempt takes its own turn. A reply that `read` cannot
    /// read is no answer: the refusals before it still count.
    async fn ask<T>(
        &self,
        place: &mut Place<'_>,
        mut url: Url,
        wanted: Wanted,
        max_bytes: usize,
        read: impl FnOnce(Answer) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let is_listener = place.priority() == Priority::Interactive;
        let latest = is_listener.then(|| Instant::now() + LISTENER_WAITS);
        let mut why = format!("{} is busy: ask again later", self.name);
        let (mut sent, mut hops, mut has_failed) = (0, 0, false);
        let is_spent = loop {
            let Some(mut turn) = place.turn(latest).await? else {
                break false;
            };
            sent += 1;
            // The turn is held until the reply is in, and a refusal holds
            // later requests in its zone back before the turn is given up.
            match self.fetch(&turn, &url, wanted, max_bytes).await {
                Ok(answer) => {
                    let reply = read(answer)?;
                    turn.answered();
                    return Ok(reply);
                }
                Err(Failure::Final(error)) => return Err(error),
                // Another request, which has all its attempts to come.
                Err(Failure::Moved(to)) => {
                    turn.answered();
                    if hops == MOST_HOPS {
                        return Err(self.failed("redirected too often"));
                    }
                    (url, hops, sent, has_failed) = (to, hops + 1, 0, false);
                }
                Err(Failure::Retryable {
                    zone,
                    message,
                    is_busy,
                    advice,
                }) => {
                    turn.refused(zone, advice).await;
                    (why, has_failed) = (message, !is_busy);
                    if sent == BUSY_ATTEMPTS || has_failed && sent >= FAILED_ATTEMPTS {
                        break true;
                    }
                }
            }
        };
        let rest = Some(self.gate.rests(place.zone)).filter(|rest| !rest.is_zero());
        // The only place that tells a cooldown from a failure of what was asked
        // for. Attempts that are spent within a short one are a failure.
        let is_held = !has_failed && rest.is_some_and(|rest| !is_spent || rest > LISTENER_WAITS);
        Err(Error {
            lasting: is_held.then_some(crate::Lasting::Held { sent: sent > 0 }),
            ..Error::busy(why, rest)
        })
    }

    /// Sends one request on this turn.
    async fn fetch(
        &self,
        turn: &Turn<'_, '_>,
        url: &Url,
        wanted: Wanted,
        max_bytes: usize,
    ) -> Result<Answer, Failure> {
        // A build for tests sends nothing beyond this machine, whatever
        // address it was given.
        #[cfg(any(test, feature = "fake"))]
        if !on_loopback(url) {
            return Err(Failure::Final(self.failed(REFUSED_BY_TESTS)));
        }
        // Only the service itself is told who asks, and never for a picture.
        let is_own = wanted == Wanted::Json && is_same_service(url, &self.base_url);
        let accept = match wanted {
            Wanted::Json => "application/json",
            Wanted::Picture => "image/jpeg, image/png",
        };
        let mut request = self.http.get(url.clone()).header(ACCEPT, accept);
        if is_own {
            request = request.headers(self.credentials.clone());
        }
        if *self.stopped.borrow() {
            return Err(Failure::Final(self.when_stopped()));
        }
        self.gate.check().map_err(Failure::Final)?;
        let is_first = self.gate.sending(wanted);
        let no_reply = |error: &reqwest::Error, otherwise: &str| {
            if !error.is_timeout() {
                let is_unreached = is_first && error.is_connect();
                let lasting = is_unreached.then_some(crate::Lasting::Unreached);
                return Failure::Final(Error {
                    lasting,
                    ..self.failed(otherwise)
                });
            }
            Failure::Retryable {
                message: format!("{} did not answer in time", self.name),
                is_busy: false,
                zone: Zone::Global,
                advice: None,
            }
        };
        let mut response = request
            .send()
            .await
            .map_err(|error| no_reply(&error, "could not be reached"))?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let advice = advice(headers);
        let zone = match headers.get("x-ratelimit-zone").map(HeaderValue::as_bytes) {
            Some(b"search") => Zone::Search,
            None => turn.zone(),
            _ => Zone::Global,
        };
        let is_busy = matches!(status, 503 | 429) || status == 403 && self.habits.busy_is_403;
        // Before the body is read: that may fail, or never end. A reply that is sent
        // for again starts the same rest itself.
        if !is_busy && !matches!(status, 500 | 502 | 504) && none_remain(headers) {
            turn.spent(zone, advice).await;
        }
        if matches!(status, 301 | 302 | 307 | 308)
            && let Some(to) = moved(url, headers)
            && (is_own && is_same_service(&to, url) || self.holds_pictures(&to))
        {
            return Err(Failure::Moved(to));
        }
        // No picture is there, whatever the page says that came instead.
        if matches!(status, 404 | 410) && wanted == Wanted::Picture {
            let body = Vec::new();
            return Ok(Answer { status, body });
        }
        match status {
            200 | 404 => {}
            _ if is_busy => {
                let limit = limit(headers);
                return Err(Failure::Retryable {
                    message: format!("{} is busy ({status}{limit}): ask again later", self.name),
                    is_busy,
                    zone,
                    advice,
                });
            }
            500 | 502 | 504 => {
                return Err(Failure::Retryable {
                    message: format!("{} failed ({status})", self.name),
                    is_busy,
                    zone: Zone::Global,
                    advice,
                });
            }
            401 | 403 if is_own => {
                let why = format!("{} refuses who is asking ({status})", self.name);
                return Err(Failure::Final(Error::denied(why)));
            }
            400..=499 => {
                let what = format!("will not take this request ({status})");
                return Err(Failure::Final(self.failed(&what)));
            }
            _ => return Err(Failure::Final(self.failed(&format!("failed ({status})")))),
        }
        let name = self.name;
        let unusable = |what: &str| Failure::Final(Error::source(format!("{name}'s reply {what}")));
        let too_large = || {
            Failure::Final(Error {
                lasting: Some(crate::Lasting::TooLarge),
                ..Error::source(format!("{name}'s reply was too large"))
            })
        };
        let any = wanted == Wanted::Picture || status == 404 && self.habits.nothing_is_a_page;
        // Else only JSON is a reply: a page from something between here and the
        // service is a failure.
        if !any && !is_json(headers, self.habits.json_as_javascript) {
            return Err(unusable(&format!("({status}) was not JSON")));
        }
        let gzip = gzipped(headers)
            .ok_or_else(|| unusable("was in an encoding that it was not asked for"))?;
        // Where the reply says its size, nothing of one too large is read.
        let size = response.content_length();
        if size.is_some_and(|size| size > max_bytes as u64) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| no_reply(&error, "cut its reply off"))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(too_large());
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
                return Err(too_large());
            }
            bytes = plain;
        }
        Ok(Answer {
            status,
            body: bytes,
        })
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("name", &self.name)
            .field("habits", &self.habits)
            .field("gate", &self.gate)
            .finish_non_exhaustive()
    }
}

/// Whether requests of one kind may be sent, which may be set otherwise at any time.
#[derive(Debug)]
pub struct Switch(watch::Sender<bool>);

impl Switch {
    /// One that is on or off to begin with.
    pub fn new(is_on: bool) -> Self {
        Self(watch::Sender::new(is_on))
    }

    /// Turns it. Whatever went [only while](Lookup::only_while) it was on ends with it.
    pub fn set(&self, is_on: bool) {
        self.0.send_replace(is_on);
    }

    /// Whether it is on.
    pub fn is_on(&self) -> bool {
        *self.0.borrow()
    }
}

/// A lookup queued with one client, for one request or several.
#[derive(Debug)]
pub struct Lookup<'a> {
    client: &'a Client,
    place: Place<'a>,
    /// Sends nothing once this is false.
    allowed: Option<watch::Receiver<bool>>,
}

impl Lookup<'_> {
    /// Breaks this lookup off, as held, as soon as `allowed` is off, whether it waits for
    /// its turn, is under way or is to be sent again.
    pub fn only_while(mut self, allowed: &Switch) -> Self {
        self.allowed = Some(allowed.0.subscribe());
        self
    }

    /// Sends one request on this lookup's next turn and returns the reply:
    /// JSON, with status 200 or 404, of `max_bytes` at most, as it is sent
    /// and once it is decompressed.
    ///
    /// A busy service (429 or 503) holds later requests in its zone back for
    /// as long as it asks, or longer each time if it does not say.
    /// The request is then sent again, 5 times in
    /// all at most. One that the service fails to answer (500, 502, 504 or no
    /// reply in time) is sent twice, after a rest of the same kind. A redirect
    /// within the service is followed, 4 times at most, by a request with as many
    /// attempts of its own, so up to 25 are sent for one lookup. Anything else
    /// is a failure at once. A listener's last request never starts later than
    /// 20 seconds after the first was asked for, whatever it waited for.
    pub async fn get(&mut self, path: &str, max_bytes: usize) -> Result<Reply, Error> {
        let name = self.client.name;
        let url = self.client.below(path);
        self.send(url, Wanted::Json, max_bytes, |Answer { status, body }| {
            let body = String::from_utf8(body)
                .map_err(|_| Error::unreadable(format!("{name}'s reply was not UTF-8")))?;
            Ok(Reply { status, body })
        })
        .await
    }

    /// Downloads the picture at this address, or `None` if it is not there. The
    /// address and each redirect from it have to be on one of the service's
    /// [hosts](Habits::hosts). No credential is sent. It takes its turns, and
    /// is sent again, as [`get`](Self::get) is.
    pub async fn picture(&mut self, address: &str) -> Result<Option<Download>, Error> {
        let url = Url::parse(address).ok();
        let url = url.filter(|url| self.client.holds_pictures(url));
        let url = url.ok_or_else(|| self.client.failed("has no pictures at such an address"));
        self.send(url, Wanted::Picture, MOST_PICTURE_BYTES, |answer| {
            Ok((answer.status == 200).then_some(Download(answer.body)))
        })
        .await
    }

    /// Asks at this address, if it is one. A client that was stopped says so
    /// first, whatever the address.
    async fn send<T>(
        &mut self,
        url: Result<Url, Error>,
        wanted: Wanted,
        max_bytes: usize,
        read: impl FnOnce(Answer) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let Self {
            client,
            place,
            allowed,
        } = self;
        let mut stopped = client.stopped.subscribe();
        let withdrawn = async {
            match allowed {
                Some(allowed) => allowed.wait_for(|is_allowed| !*is_allowed).await.is_ok(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => {
                Err(client.when_stopped())
            }
            true = withdrawn => Err(Error::held(None)),
            result = async { client.ask(place, url?, wanted, max_bytes, read).await } => result,
        }
    }
}

/// Whether an address is plain HTTP to this machine, with no credentials in
/// it. The host has to be a loopback address itself: what a name stands for,
/// `localhost` too, is up to whoever resolves it.
fn on_loopback(url: &Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(_)) | None => false,
    };
    loopback && url.scheme() == "http" && is_plain(url)
}

/// Where a redirect leads.
fn moved(from: &Url, headers: &HeaderMap) -> Option<Url> {
    from.join(headers.get(LOCATION)?.to_str().ok()?).ok()
}

/// Whether an address is of the same service as another: the same scheme, host
/// and port. A redirect has no business anywhere else, where neither the pace nor
/// the credential is for, unless the service is known to use that host.
fn is_same_service(to: &Url, from: &Url) -> bool {
    // An origin alone would not do: a `blob:` address has that of the one in it.
    is_plain(to) && to.scheme() == from.scheme() && to.origin() == from.origin()
}

/// Whether an address is on one of these hosts or below one, over HTTPS at its
/// own port.
fn is_on(url: &Url, hosts: &[&str]) -> bool {
    let is_host = |host: &str| {
        // Each name before it has to be one: `.pictures.example` is no host.
        let below = |of: &&str| {
            let sub = host.strip_suffix(of).and_then(|sub| sub.strip_suffix('.'));
            sub.is_some_and(|sub| sub.split('.').all(|name| !name.is_empty()))
        };
        hosts.iter().any(|of| host == *of || below(of))
    };
    is_plain(url)
        && url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(is_host)
}

/// Whether an address has no user name or password in it.
fn is_plain(url: &Url) -> bool {
    url.username().is_empty() && url.password().is_none()
}

/// Whether a reply says that it is JSON, or a script where that may be JSON too.
fn is_json(headers: &HeaderMap, or_javascript: bool) -> bool {
    let kind = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let kind = kind.unwrap_or_default().to_ascii_lowercase();
    kind.starts_with("application/json") || or_javascript && kind.starts_with("text/javascript")
}

/// How long a reply asks for the service to be left alone, if it says: in
/// `Retry-After`, as seconds or a date, or else in the headers that
/// MusicBrainz has beside it, the seconds until its limit resets or the time
/// when it does. A time is read against the reply's own `Date`, or this
/// machine's clock when it has none that can be read. No time at all is no
/// advice, so a `Retry-After` of 0 leaves it to the headers after it.
fn advice(headers: &HeaderMap) -> Option<Duration> {
    let text = |name: HeaderName| headers.get(name)?.to_str().ok();
    let number = |text: &str| {
        let seconds = match text.parse::<u64>() {
            Ok(seconds) => seconds,
            Err(_) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => u64::MAX,
            Err(_) => return None,
        };
        Some(Duration::from_secs(seconds))
    };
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
            .and_then(|since| since.checked_sub(replied().duration_since(UNIX_EPOCH).ok()?)),
    ];
    in_reply.into_iter().flatten().find(|wait| !wait.is_zero())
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
    use image::ImageFormat;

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

    /// A name that is not found and a network that is not there are told alike.
    #[tokio::test]
    async fn service_is_unreached_only_without_a_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let client = Client::on_loopback(&TIN_WEATHER, &url, None).unwrap();
        // It hangs up on whoever connects, without a word.
        let hang_up = async { drop(listener.accept().await.unwrap()) };
        let (cut, ()) = tokio::join!(client.operation(get(&client, "there")), hang_up);
        assert!(!cut.unwrap_err().is_unreached());
        // No test is ever given this port, so it stays without a listener.
        let nobody = Client::on_loopback(&TIN_WEATHER, "http://127.0.0.1:1/", None).unwrap();
        let refused = nobody.operation(get(&nobody, "there")).await.unwrap_err();
        assert!(refused.is_unreached());
        // The same as a second request, and where nobody knows what was before it.
        let second = async {
            get(&nobody, "there").await.unwrap_err();
            get(&nobody, "there").await
        };
        assert!(!nobody.operation(second).await.unwrap_err().is_unreached());
        assert!(!get(&nobody, "there").await.unwrap_err().is_unreached());
        assert!(!refused.is_held() && !refused.is_busy());
        assert_eq!(refused.to_string(), "Tin Weather could not be reached");

        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        for status in [400, 429, 500, 503] {
            fake.reply("there".to_owned(), status, &[], "");
            let failed = client.operation(get(&client, "there")).await.unwrap_err();
            assert!(!failed.is_unreached(), "{status}");
        }
    }

    #[tokio::test]
    async fn credential_in_a_header_of_its_own_goes_to_the_service_alone() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        let client = client.with_credential("api-key", "SENTINEL").unwrap();
        fake.reply("busy".to_owned(), 503, &[], "");
        let failed = get(&client, "busy").await.unwrap_err();
        let there = format!("{}there", fake.base_url());
        fake.reply("moved".to_owned(), 302, &[("Location", &there)], "");
        for path in ["moved", "front"] {
            download(&client, &format!("{}{path}", fake.base_url()))
                .await
                .unwrap();
        }
        let sent = fake.seen().into_iter().map(|seen| {
            let key = seen.header("api-key").map(str::to_owned);
            (seen.path, seen.authorization, key)
        });
        for (path, authorization, key) in sent {
            let expected = match path.as_str() {
                "/api/busy" => ("Token", Some("SENTINEL")),
                _ => ("", None),
            };
            assert_eq!((authorization.as_str(), key.as_deref()), expected, "{path}");
        }
        for shown in [
            format!("{client:?}"),
            format!("{:?}", client.join(Priority::Interactive)),
            format!("{failed:?} {failed}"),
            format!("{:?}", fake.seen()),
        ] {
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
        for (header, value) in [("api-key", "SENTINEL\n"), ("api key", "SENTINEL")] {
            let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
            let broken = client.with_credential(header, value).unwrap_err();
            let why = "Tin Weather's credential cannot be sent";
            assert_eq!(broken.to_string(), why);
        }
    }

    #[tokio::test]
    async fn key_in_the_address_is_never_shown() {
        let fake = fake();
        let address = format!("{}SENTINEL", fake.base_url());
        let client = Client::on_loopback(&TIN_WEATHER, &address, None).unwrap();
        let answers = [
            ("busy", 503),
            ("failed", 500),
            ("denied", 403),
            ("wrong", 400),
            ("moved", 302),
            ("page", 200),
        ];
        let elsewhere = [("Location", "http://localhost/")];
        for (path, status) in answers {
            fake.reply(format!("SENTINEL/{path}"), status, &elsewhere, "");
            let failed = get(&client, path).await.unwrap_err();
            let shown = format!("{failed:?} {failed}");
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
        let outside = get(&client, "../nothing").await.unwrap_err();
        let gone = Client::new(&TIN_WEATHER, "http:SENTINEL:x", None).unwrap_err();
        let lookup = client.join(Priority::Interactive);
        for shown in [
            format!("{client:?} {lookup:?}"),
            format!("{outside:?} {gone:?}"),
        ] {
            assert!(!shown.contains("SENTINEL"), "{shown}");
        }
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
        assert!(failed.is_too_large() && failed.is_unreadable());
        assert_eq!(failed.to_string(), "Tin Weather's reply was too large");
    }

    #[tokio::test]
    async fn javascript_is_json_only_where_it_is_a_habit() {
        let fake = fake();
        let client = || Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let strict = client();
        let lenient = client().with(Habits {
            json_as_javascript: true,
            ..HABITS
        });
        let script = [("Content-Type", "text/javascript; charset=utf-8")];
        for status in [200, 404] {
            fake.reply("script".to_owned(), status, &script, "{}");
            let failed = get(&strict, "script").await.unwrap_err();
            let why = format!("Tin Weather's reply ({status}) was not JSON");
            // One that does not last, unlike a reply that cannot be read.
            assert_eq!(failed, Error::source(why));
            let body = "{}".to_owned();
            assert_eq!(get(&lenient, "script").await, Ok(Reply { status, body }));
        }
    }

    #[tokio::test]
    async fn stopped_client_says_so_whatever_the_address() {
        let client = Client::on_loopback(&TIN_WEATHER, "http://127.0.0.1:9/", None).unwrap();
        client.stop();
        let stopped = client.when_stopped();
        assert_eq!(get(&client, "//other.example/").await, Err(stopped.clone()));
        assert_eq!(download(&client, "front.jpeg").await, Err(stopped));
    }

    #[tokio::test]
    async fn redirect_to_elsewhere_is_a_failure_and_is_not_followed() {
        let (fake, elsewhere) = (fake(), fake());
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        // Another port, and another host that would lead back here.
        let port = format!("{}there", elsewhere.base_url());
        let host = format!("{}there", fake.base_url().replace("127.0.0.1", "localhost"));
        for (nth, there) in [port, host].iter().enumerate() {
            for status in [301, 302, 307, 308] {
                fake.reply(format!("moved{nth}"), status, &[("Location", there)], "");
                let failed = get(&client, &format!("moved{nth}")).await.unwrap_err();
                assert_eq!(failed.to_string(), format!("Tin Weather failed ({status})"));
            }
        }
        assert!(elsewhere.seen().is_empty());
        assert!(
            fake.seen()
                .iter()
                .all(|seen| seen.path.starts_with("/api/moved"))
        );
        assert_eq!(fake.seen().len(), 8);
    }

    #[tokio::test]
    async fn redirect_within_the_service_is_followed() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        let json = [("Content-Type", "application/json")];
        fake.reply("there?a=b+c".to_owned(), 200, &json, "1");
        let whole = format!("{}there?a=b+c", fake.base_url());
        for status in [301, 302, 307, 308] {
            for there in ["/api/there?a=b+c", "there?a=b+c", &whole] {
                fake.reply("moved".to_owned(), status, &[("Location", there)], "");
                assert_eq!(
                    get(&client, "moved").await.unwrap().body,
                    "1",
                    "{status} {there}"
                );
                let last = fake.seen().pop().unwrap();
                assert_eq!(last.path, "/api/there?a=b+c");
                assert_eq!(last.authorization, "Token");
            }
        }
        // No other status is one, nor is one that does not say where.
        fake.reply(
            "moved".to_owned(),
            303,
            &[("Location", "/api/there?a=b+c")],
            "",
        );
        assert!(get(&client, "moved").await.is_err());
        fake.reply("moved".to_owned(), 301, &[], "");
        let failed = get(&client, "moved").await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather failed (301)");
    }

    #[tokio::test]
    async fn fifth_redirect_is_not_followed() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        for (from, to) in [("1", "2"), ("2", "3"), ("3", "4"), ("4", "5"), ("5", "6")] {
            fake.reply(from.to_owned(), 301, &[("Location", to)], "");
        }
        let json = [("Content-Type", "application/json")];
        fake.reply("6".to_owned(), 200, &json, "1");
        let failed = get(&client, "1").await.unwrap_err();
        assert_eq!(failed.to_string(), "Tin Weather redirected too often");
        assert_eq!(fake.seen().len(), 5);
        assert_eq!(get(&client, "2").await.unwrap().body, "1");
    }

    #[test]
    fn redirect_keeps_the_scheme_host_and_port() {
        let leads = |from: &str, to: &'static str| {
            let headers = [(LOCATION, HeaderValue::from_static(to))];
            let from = from.parse().unwrap();
            let to = moved(&from, &headers.into_iter().collect());
            to.filter(|to| is_same_service(to, &from)).map(String::from)
        };
        let from = "https://mirror.example/ws/2/release/1?fmt=json";
        for to in [
            "/ws/2/release/2",
            "2",
            "https://mirror.example:443/ws/2/release/2",
        ] {
            let there = leads(from, to).unwrap();
            assert_eq!(there, "https://mirror.example/ws/2/release/2", "{to}");
        }
        for to in [
            "http://mirror.example/ws/2/release/2",
            "http://mirror.example:443/ws/2/release/2",
            "https://mirror.example:5000/ws/2/release/2",
            "https://other.example/ws/2/release/2",
            "//other.example/ws/2/release/2",
            "https://mirror.example.other.example/",
            "https://name@mirror.example/ws/2/release/2",
            "data:application/json,1",
            "blob:https://mirror.example/key",
            "https://",
        ] {
            assert_eq!(leads(from, to), None, "{to}");
        }
        assert_eq!(
            leads("http://mirror.example/", "https://mirror.example/"),
            None
        );
    }

    #[test]
    fn test_address_is_plain_http_on_loopback() {
        for url in [
            "https://example.com/api/",
            "http://127.0.0.1:@example.com/api/",
            "http://localhost:1@example.com/api/",
            "http://user:secret@127.0.0.1:9/api/",
            "https://127.0.0.1:9/api/",
            "http://localhost:9/api/",
        ] {
            assert!(
                Client::on_loopback(&TIN_WEATHER, url, None).is_err(),
                "{url}"
            );
        }
        let six = Client::on_loopback(&TIN_WEATHER, "http://[::1]:9/api", None);
        assert_eq!(six.unwrap().base_url.as_str(), "http://[::1]:9/api/");
    }

    #[test]
    fn request_goes_below_the_address_and_nowhere_else() {
        let below = |base: &str, path: &str| {
            let client = Client::new(&TIN_WEATHER, base, None).unwrap();
            client.below(path).map(String::from)
        };
        for (base, path, expected) in [
            ("http://localhost", "discid/x", "http://localhost/discid/x"),
            (
                "http://127.0.0.1",
                ".example/api/",
                "http://127.0.0.1/.example/api/",
            ),
            (
                "http://[::1]:9/ws/2",
                "discid/x?a=b+c",
                "http://[::1]:9/ws/2/discid/x?a=b+c",
            ),
            (
                "https://mirror.example/ws/2/",
                "discid/-",
                "https://mirror.example/ws/2/discid/-",
            ),
        ] {
            assert_eq!(below(base, path).unwrap(), expected);
        }
        for path in [
            "http://other.example/",
            "//other.example/",
            "/elsewhere",
            "../elsewhere",
        ] {
            let refused = below("http://127.0.0.1/ws/2", path).unwrap_err();
            assert_eq!(
                refused.to_string(),
                "Tin Weather has no such address",
                "{path}"
            );
        }
        for base in ["", "mirror.example/ws/2", "mailto:somebody@mirror.example"] {
            assert!(Client::new(&TIN_WEATHER, base, None).is_err(), "{base}");
        }
    }

    /// `scripts/check-shipped-server.py` finds a server that has the guard by
    /// this marker alone. Whatever else the message says, it has to stay, or a
    /// server that asks nobody could ship.
    #[test]
    fn refusal_by_a_test_build_has_the_marker_that_no_shipped_server_may() {
        assert!(REFUSED_BY_TESTS.contains("RITORNEL_TEST_"));
    }

    #[tokio::test]
    async fn test_build_sends_nothing_beyond_loopback() {
        for (base, path) in [
            ("https://mirror.example/ws/2/", "discid/x"),
            ("http://192.0.2.1/", "discid/x"),
            ("http://localhost:5000/ws/2/", "discid/x"),
            ("http://localhost", "discid/x"),
            ("http://localhost.", "discid/x"),
            ("http://127.0.0.1.example/", "discid/x"),
            // Names that are kept for tests and for home networks.
            ("http://test.invalid/", "discid/x"),
            ("http://loopback.test/", "discid/x"),
            ("http://mirror.local/", "discid/x"),
            ("http://mirror.internal/", "discid/x"),
            ("http://mirror.home.arpa/", "discid/x"),
            ("https://127.0.0.1:9/", "discid/x"),
        ] {
            let client = Client::new(&TIN_WEATHER, base, None).unwrap();
            let failed = get(&client, path).await.unwrap_err();
            assert_eq!(
                failed.to_string(),
                format!("Tin Weather {REFUSED_BY_TESTS}"),
                "{base}"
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

    const HABITS: Habits = Habits {
        hosts: &["pictures.example"],
        busy_is_403: false,
        nothing_is_a_page: false,
        json_as_javascript: false,
    };

    /// A picture of 3 by 2 pixels.
    fn picture(format: ImageFormat) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        let picture = image::DynamicImage::new_rgb8(3, 2);
        picture.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    async fn download(client: &Client, address: &str) -> Result<Option<Download>, Error> {
        client.join(Priority::Background).picture(address).await
    }

    #[tokio::test]
    async fn picture_is_downloaded_through_a_redirect_without_the_credential() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        let file = picture(ImageFormat::Jpeg);
        fake.reply("front".to_owned(), 302, &[("Location", "there")], "");
        // Whatever it is called.
        fake.reply("there".to_owned(), 200, &[], &file);
        let there = download(&client, &format!("{}front", fake.base_url())).await;
        assert_eq!(there.unwrap().unwrap().decode(), Ok(file));
        let seen = fake.seen();
        assert_eq!(seen.len(), 2);
        for seen in seen {
            assert_eq!(seen.authorization, "");
            assert_eq!(seen.user_agent, USER_AGENT);
        }
    }

    #[tokio::test]
    async fn picture_that_is_not_there_is_an_answer() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        for status in [404, 410] {
            fake.reply("gone".to_owned(), status, &[], "<p>Gone</p>");
            let gone = download(&client, &format!("{}gone", fake.base_url())).await;
            assert_eq!(gone, Ok(None), "{status}");
        }
        assert!(get(&client, "gone").await.is_err());
    }

    #[tokio::test]
    async fn page_in_place_of_a_picture_is_not_read() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        fake.reply("gone".to_owned(), 404, &[], "<p>Gone</p>");
        // The page itself never comes.
        let _held = fake.cut("gone");
        let gone = download(&client, &format!("{}gone", fake.base_url())).await;
        assert_eq!(gone, Ok(None));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn picture_is_asked_of_the_hosts_that_hold_them_alone() {
        let (fake, elsewhere) = (fake(), fake());
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let there = format!("{}there", elsewhere.base_url());
        fake.reply("moved".to_owned(), 302, &[("Location", &there)], "");
        let moved = download(&client, &format!("{}moved", fake.base_url())).await;
        assert_eq!(moved.unwrap_err().to_string(), "Tin Weather failed (302)");
        for address in [&*there, "", "front.jpeg", "file:///front.jpeg"] {
            let refused = download(&client, address).await.unwrap_err();
            let why = "Tin Weather has no pictures at such an address";
            assert_eq!(refused.to_string(), why, "{address}");
        }
        assert_eq!(fake.seen().len(), 1);
        assert_eq!(elsewhere.seen(), []);
    }

    #[test]
    fn hosts_of_pictures_are_over_https_and_at_their_own_port() {
        let client = Client::new(&TIN_WEATHER, "https://tin.example/", None).unwrap();
        let client = client.with(HABITS);
        let holds = |address: &str| client.holds_pictures(&address.parse().unwrap());
        for address in [
            "https://pictures.example/front",
            "https://PICTURES.example:443/front",
            "https://a.b.pictures.example/front",
        ] {
            assert!(holds(address), "{address}");
        }
        for address in [
            "http://pictures.example/front",
            "https://pictures.example:8443/front",
            "https://name@pictures.example/front",
            "https://pictures.example.other.example/front",
            "https://notpictures.example/front",
            "https://pictures.example./front",
            "https://.pictures.example/front",
            "https://..pictures.example/front",
            "https://.a.pictures.example/front",
            "https://a..pictures.example/front",
            "https://tin.example/front",
            "https://127.0.0.1/front",
            "blob:https://pictures.example/front",
            "data:image/png,1",
        ] {
            assert!(!holds(address), "{address}");
        }
    }

    /// An address may have run out, which says nothing of the credential.
    #[tokio::test]
    async fn refused_picture_does_not_deny_who_asks() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), Some("Token")).unwrap();
        fake.reply("front".to_owned(), 403, &[], "");
        let refused = download(&client, &format!("{}front", fake.base_url())).await;
        let refused = refused.unwrap_err();
        let why = "Tin Weather will not take this request (403)";
        assert_eq!(refused.to_string(), why);
        assert!(!refused.is_denied());
        assert!(get(&client, "front").await.unwrap_err().is_denied());
    }

    #[tokio::test]
    async fn service_may_say_that_it_is_busy_with_a_403() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let client = client.with(Habits {
            busy_is_403: true,
            ..HABITS
        });
        let file = picture(ImageFormat::Png);
        fake.reply("front".to_owned(), 200, &[], &file);
        fake.refuse_once("front".to_owned(), 403, &[]);
        let there = download(&client, &format!("{}front", fake.base_url())).await;
        assert_eq!(there.unwrap().unwrap().decode(), Ok(file));
        assert_eq!(fake.seen().len(), 2);
    }

    #[tokio::test]
    async fn picture_is_no_larger_than_allowed() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let address = format!("{}large", fake.base_url());
        let mut large = vec![0; MOST_PICTURE_BYTES];
        fake.reply("large".to_owned(), 200, &[], &large);
        assert!(download(&client, &address).await.unwrap().is_some());
        large.push(0);
        fake.reply("large".to_owned(), 200, &[], &large);
        let refused = download(&client, &address).await.unwrap_err();
        assert_eq!(refused.to_string(), "Tin Weather's reply was too large");
    }

    #[tokio::test]
    async fn reply_that_says_it_is_too_large_is_not_read() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let json = [("Content-Type", "application/json")];
        fake.reply("over".to_owned(), 200, &json, "1".repeat(1025));
        // Its body never comes.
        let _held = fake.cut("over");
        let refused = get(&client, "over").await.unwrap_err();
        assert_eq!(refused.to_string(), "Tin Weather's reply was too large");
        assert!(refused.is_too_large() && refused.is_unreadable());
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn reply_that_does_not_say_its_size_is_no_larger_than_allowed() {
        let fake = fake();
        let client = Client::on_loopback(&TIN_WEATHER, &fake.base_url(), None).unwrap();
        let headers = [
            ("Content-Type", "application/json"),
            ("Transfer-Encoding", "chunked"),
        ];
        for (path, bytes) in [("most", 1024), ("over", 1025)] {
            let body = format!("{bytes:x}\r\n{}\r\n0\r\n\r\n", "1".repeat(bytes));
            fake.reply(path.to_owned(), 200, &headers, body);
        }
        assert_eq!(get(&client, "most").await.unwrap().body.len(), 1024);
        let refused = get(&client, "over").await.unwrap_err();
        assert_eq!(refused.to_string(), "Tin Weather's reply was too large");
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
        assert!(failed.is_too_large() && failed.is_unreadable());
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
        for name in ["retry-after", "x-ratelimit-reset", "x-ratelimit-reset-in"] {
            assert!(read(&[now, (name, "99999999999999999999")]).unwrap() > 1 << 60);
        }
        // No time at all, one that has passed, and what cannot be read.
        for none in [
            "0",
            "",
            "soon",
            "-1",
            "1.5",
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
        for none in ["1772618400", "1772618399", "0", "soon"] {
            assert_eq!(read(&[now, ("x-ratelimit-reset", none)]), None, "{none}");
        }
        assert_eq!(read(&[now]), None);
    }
}
