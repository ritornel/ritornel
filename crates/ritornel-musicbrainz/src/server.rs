//! Which MusicBrainz server is asked, and how fast.

use std::cell::Cell;
use std::fmt;
use std::time::Duration;

use url::Url;

/// The host of the public service.
const PUBLIC: &str = "musicbrainz.org";

/// Its web service.
const PUBLIC_URL: &str = "https://musicbrainz.org/ws/2/";

/// The least pace the public service is asked at: it takes one request a
/// second.
const PUBLIC_PACE_MS: u32 = 1_000;

/// A MusicBrainz server's web service, and the least time between the starts
/// of two requests to it. There is no other way to make one than
/// [`Server::new`], so none asks the public service faster than it takes. The
/// default is that service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    url: String,
    pace: Duration,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            url: PUBLIC_URL.to_owned(),
            pace: crate::DESCRIPTION.pace,
        }
    }
}

impl Server {
    /// The server at `url`, or else the public one, asked every `pace_ms`
    /// milliseconds at most, or else every 1,100. The public service is known
    /// by its name.
    pub fn new(url: Option<&str>, pace_ms: Option<u32>) -> Result<Self, ServerError> {
        let mut server = Self::default();
        let mut public = true;
        if let Some(url) = url {
            let url = web_service(url).ok_or(ServerError::Url)?;
            let host = url.host_str().unwrap_or_default().trim_end_matches('.');
            public = host
                .strip_suffix(PUBLIC)
                .is_some_and(|under| under.is_empty() || under.ends_with('.'));
            if public && url.scheme() != "https" {
                return Err(ServerError::Plain);
            }
            server.url = url.into();
        }
        if let Some(pace_ms) = pace_ms {
            if public && pace_ms < PUBLIC_PACE_MS {
                return Err(ServerError::Pace);
            }
            server.pace = Duration::from_millis(pace_ms.into());
        }
        Ok(server)
    }

    /// The address of its web service.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The least time between the starts of two requests to it.
    pub fn pace(&self) -> Duration {
        self.pace
    }
}

/// The address of a web service, if it is written as one. A parser corrects
/// what is not: it drops a tab, and takes the first part of a path for a host
/// that is missing. So nothing that it would correct is taken.
fn web_service(text: &str) -> Option<Url> {
    if text.contains(|char: char| char.is_control() || char.is_whitespace()) {
        return None;
    }
    let corrected = Cell::new(false);
    let url = Url::options()
        .syntax_violation_callback(Some(&|_| corrected.set(true)))
        .parse(text)
        .ok()?;
    let usable = matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    (usable && !corrected.get()).then_some(url)
}

/// Why a server cannot be asked. Each begins with the setting at fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerError {
    /// The address is not one of a web service.
    Url,
    /// It is the public service over plain HTTP.
    Plain,
    /// The pace is faster than the public service takes.
    Pace,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url => f.write_str(
                "url must be an http or https address, such as http://mirror.example/ws/2, with \
                 no space, user name, password, query or fragment",
            ),
            Self::Plain => write!(f, "url must be https for {PUBLIC}"),
            Self::Pace => write!(f, "pace_ms must be {PUBLIC_PACE_MS} or more for {PUBLIC}"),
        }
    }
}

impl std::error::Error for ServerError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_service_is_the_default() {
        let server = Server::new(None, None).unwrap();
        assert_eq!(server, Server::default());
        assert_eq!(server.url(), "https://musicbrainz.org/ws/2/");
        assert_eq!(server.pace(), Duration::from_millis(1_100));
    }

    #[test]
    fn public_service_is_asked_no_faster_than_it_takes() {
        for public in [
            None,
            Some("https://musicbrainz.org/ws/2"),
            Some("https://MusicBrainz.org./ws/2"),
            Some("https://beta.musicbrainz.org/ws/2"),
        ] {
            for pace in [0, 999] {
                assert_eq!(
                    Server::new(public, Some(pace)),
                    Err(ServerError::Pace),
                    "{public:?}"
                );
            }
            let taken = Server::new(public, Some(1_000)).unwrap();
            assert_eq!(taken.pace(), Duration::from_secs(1), "{public:?}");
        }
    }

    #[test]
    fn another_server_is_asked_at_any_pace() {
        for other in [
            "http://mirror.example/ws/2",
            "https://notmusicbrainz.org/ws/2",
            "https://musicbrainz.org.mirror.example/ws/2",
            "http://[::1]:5000/ws/2",
        ] {
            let taken = Server::new(Some(other), Some(0)).unwrap();
            assert_eq!((taken.url(), taken.pace()), (other, Duration::ZERO));
        }
    }

    #[test]
    fn public_service_is_asked_over_https() {
        for public in [
            "http://musicbrainz.org/ws/2",
            "http://beta.musicbrainz.org/",
        ] {
            assert_eq!(Server::new(Some(public), None), Err(ServerError::Plain));
        }
    }

    #[test]
    fn address_that_cannot_be_asked_is_refused() {
        for bad in [
            "",
            "mirror.example/ws/2",
            "mirror.example:5000/ws/2",
            "http://",
            "http:///ws/2",
            "http:mirror.example/ws/2",
            "http:/ws/2/http://test",
            "http://\t/ws/2",
            "http://mirror.example/ws/2\n",
            " http://mirror.example/ws/2",
            "http://mirror.example/ws /2",
            "http://mirror.example/ws/2\u{a0}",
            "http:\\\\mirror.example\\ws",
            "http://mirror.example:port/ws/2",
            "ftp://mirror.example/ws/2",
            "file:///ws/2",
            "http://name:password@mirror.example/ws/2",
            "http://name@mirror.example/ws/2",
            "http://mirror.example/ws/2?fmt=json",
            "http://mirror.example/ws/2#top",
        ] {
            assert_eq!(
                Server::new(Some(bad), None),
                Err(ServerError::Url),
                "{bad:?}"
            );
        }
    }
}
