//! Settings. Each is read from its flag, then its `RITORNEL_*` environment
//! variable, then `config.toml` in the data directory, then its default. See
//! "Configuration and logging" in docs/internals/server.md.
//!
//! `config.toml` holds only what the server needs as it starts, and a
//! container needs no file at all. The backup folder is here because a
//! migration needs it before it opens a database, and the name because a
//! machine nobody sits at can be given it no other way.

use std::ffi::OsString;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use ritornel_contract::{
    DiscFlacCompression, DiscGapMode, DiscOutputFormat, DiscRipMode, MAX_CLIENT_TEXT,
};
use ritornel_engine::identification::{Policy, PolicyError};
use ritornel_playback::VolumeCurve;
use serde::Deserialize;
use tracing::Level;

use crate::error::io_error;
use crate::{Env, Error};

pub(crate) const LOG_LEVEL_VAR: &str = "RITORNEL_LOG_LEVEL";

pub(crate) const LISTEN_VAR: &str = "RITORNEL_LISTEN";

pub(crate) const BACKUP_DIR_VAR: &str = "RITORNEL_BACKUP_DIR";
pub(crate) const RIPS_DIR_VAR: &str = "RITORNEL_RIPS_DIR";

pub(crate) const NAME_VAR: &str = "RITORNEL_NAME";

/// The environment variable that sets the budget of the cache of masters.
pub(crate) const CACHE_BUDGET_VAR: &str = "RITORNEL_CACHE_BUDGET";

pub(crate) const VOLUME_CURVE_VAR: &str = "RITORNEL_VOLUME_CURVE";

/// The environment variable that leaves the machine's portable players and
/// cards out of a run.
pub(crate) const NO_VOLUMES_VAR: &str = "RITORNEL_NO_VOLUMES";

/// The environment variable that keeps a run's player out of the system's
/// media session.
pub(crate) const NO_MEDIA_SESSION_VAR: &str = "RITORNEL_NO_MEDIA_SESSION";

/// The environment variable that disables automatic folder scans for a run.
const NO_WATCH_VAR: &str = "RITORNEL_NO_WATCH";
const NO_LOOKUPS_VAR: &str = "RITORNEL_NO_LOOKUPS";

/// The port a server listens on when nobody has said and it is free.
pub(crate) const DEFAULT_PORT: u16 = 4747;

/// Whether `ip` is in `100.64.0.0/10`, the shared address space a tailnet
/// uses.
pub(crate) fn is_tailnet(ip: std::net::Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && (64..128).contains(&second)
}

/// Where the server listens: on loopback, the default, or on the private
/// network. Nothing else can be named, so the server never binds a public
/// address ("Listener and transport boundaries" in
/// docs/internals/linking.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listen {
    port: Option<u16>,
    private: bool,
}

impl Listen {
    /// What a server does when nobody has said: loopback, on the default
    /// port, or a port the system picks if that one is taken. A local
    /// client reads the port from `server.json` and never assumes it.
    pub const DEFAULT: Self = Self {
        port: None,
        private: false,
    };

    /// Loopback, on this port and no other. Port 0 asks the system to pick
    /// one.
    pub const fn on_port(port: u16) -> Self {
        Self {
            port: Some(port),
            private: false,
        }
    }

    /// Every interface, on this port and no other, taking connections only
    /// from loopback and private addresses: the mode a hub runs in for its
    /// satellites to reach it. Port 0 asks the system to pick one.
    pub const fn private_on_port(port: u16) -> Self {
        Self {
            port: Some(port),
            private: true,
        }
    }

    /// The setting as text: `127.0.0.1` and a port, or `private` and a
    /// port.
    fn parse(text: &str) -> Option<Self> {
        if let Some(port) = text.strip_prefix("private:") {
            return port.parse().ok().map(Self::private_on_port);
        }
        match text.parse() {
            Ok(SocketAddr::V4(address)) if *address.ip() == Ipv4Addr::LOCALHOST => {
                Some(Self::on_port(address.port()))
            }
            _ => None,
        }
    }

    /// Whether this listens beyond loopback.
    pub(crate) fn is_private(self) -> bool {
        self.private
    }

    /// The address to try first.
    pub(crate) fn address(self) -> SocketAddr {
        let ip = if self.private {
            Ipv4Addr::UNSPECIFIED
        } else {
            Ipv4Addr::LOCALHOST
        };
        (ip, self.port.unwrap_or(DEFAULT_PORT)).into()
    }

    /// The address to fall back to if the first is taken: none when
    /// someone chose the port.
    pub(crate) fn fallback(self) -> Option<SocketAddr> {
        self.port.is_none().then(|| (Ipv4Addr::LOCALHOST, 0).into())
    }

    /// Whether a connection from `peer` is served. On loopback only
    /// loopback can connect at all. In private mode a peer must be on
    /// loopback, a private or link-local network, or a tailnet. This is no
    /// firewall: behind a proxy or a container's bridge every peer looks
    /// private.
    pub(crate) fn admits(self, peer: IpAddr) -> bool {
        let peer = match peer {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 @ IpAddr::V4(_) => v4,
        };
        match peer {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || (self.private && (v4.is_private() || v4.is_link_local() || is_tailnet(v4)))
            }
            IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                // fc00::/7, unique local, and fe80::/10, link-local.
                let local = (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80;
                v6.is_loopback() || (self.private && local)
            }
        }
    }
}

impl From<Listen> for ritornel_contract::ListenOn {
    /// The setting as `server.settings` reports it. The default is
    /// reported with the port it tries first.
    fn from(listen: Listen) -> Self {
        Self {
            network: if listen.private {
                ritornel_contract::ListenNetwork::Private
            } else {
                ritornel_contract::ListenNetwork::Loopback
            },
            port: listen.port.unwrap_or(DEFAULT_PORT),
        }
    }
}

/// Startup settings for generated audio and portable files.
#[cfg(feature = "transcode")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodeConfig {
    pub workers: std::num::NonZeroUsize,
    pub budget: u64,
    pub profiles: std::collections::BTreeMap<String, ritornel_transcode::Profile>,
}

#[cfg(feature = "transcode")]
impl Default for TranscodeConfig {
    fn default() -> Self {
        use ritornel_transcode::{Dsp, Mp3, Profile, Target, TranscodeCache, TranscodePool, Vbr};
        let opus = |bitrate_kbps| Target::Opus {
            bitrate_kbps,
            complexity: 10,
            vbr: Vbr::Variable,
        };
        let profiles = [
            ("mp3-v0", Target::Mp3 { mode: Mp3::V0 }),
            ("mp3-v2", Target::Mp3 { mode: Mp3::V2 }),
            ("opus-160", opus(160)),
            ("opus-192", opus(192)),
            ("passthrough-flac", Target::Flac {}),
        ]
        .into_iter()
        .map(|(name, target)| {
            (
                name.to_owned(),
                Profile {
                    target,
                    dsp: Dsp::default(),
                },
            )
        })
        .chain([(
            "flac-cd".to_owned(),
            Profile {
                target: Target::Flac {},
                dsp: Dsp {
                    max_rate_hz: Some(44_100),
                    max_bits: Some(16),
                    ..Dsp::default()
                },
            },
        )])
        .collect();
        Self {
            workers: TranscodePool::default_workers(),
            budget: TranscodeCache::DEFAULT_BUDGET,
            profiles,
        }
    }
}

/// Placeholder transcode configuration when the `transcode` feature is disabled.
#[cfg(not(feature = "transcode"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscodeConfig;

/// What a hub may ask online services: `[lookups]` in `config.toml`, and
/// nowhere else but for `--no-lookups`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lookups {
    /// Whether it looks anything up by itself.
    pub enabled: bool,
    /// Whether MusicBrainz is asked at all, also for a listener.
    pub musicbrainz: bool,
    /// Whether Discogs is asked, which takes a token too.
    pub discogs: bool,
    /// Whether the Cover Art Archive is asked for covers.
    pub coverartarchive: bool,
    /// Whether iTunes is asked for covers at all.
    pub itunes: bool,
    /// Whether it is asked by an album's artist and title too, and not by its
    /// barcode alone.
    pub itunes_names: bool,
    /// Whether Fanart.tv is asked for pictures of artists.
    pub fanarttv: bool,
    /// Whether TheAudioDB is.
    pub theaudiodb: bool,
    /// Whether Wikimedia Commons is, and Wikidata for the names of its files.
    pub wikimedia: bool,
}

/// A run that read no settings looks nothing up by itself.
impl Default for Lookups {
    fn default() -> Self {
        Self {
            enabled: false,
            musicbrainz: true,
            discogs: true,
            coverartarchive: true,
            itunes: true,
            itunes_names: true,
            fanarttv: true,
            theaudiodb: true,
            wikimedia: true,
        }
    }
}

/// How a hub finds out which albums its releases are: `[identification]` in
/// `config.toml`, and nowhere else.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Identification {
    /// What the file changes of the shipped policy.
    pub policy: toml::Table,
}

impl Identification {
    /// The policy in force.
    pub(crate) fn policy(&self) -> Result<Policy, ConfigError> {
        Policy::effective(&self.policy)
            .map_err(|error| ConfigError::Policy("identification.policy", error))
    }
}

/// The MusicBrainz server that a hub asks, and how fast: `[musicbrainz]` in
/// `config.toml`, and nowhere else.
#[cfg(feature = "musicbrainz")]
pub use ritornel_musicbrainz::Server as MusicBrainzServer;

/// Placeholder in a build without MusicBrainz, which asks no server.
#[cfg(not(feature = "musicbrainz"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicBrainzServer {}

#[cfg(not(feature = "musicbrainz"))]
impl MusicBrainzServer {
    fn new(_: Option<&str>, _: Option<u32>) -> Result<Self, &'static str> {
        Ok(Self {})
    }
}

/// Validates a ripping filename naming template.
pub(crate) fn validate_naming_template(template: &str) -> Result<(), &'static str> {
    if template.trim().is_empty()
        || template.chars().count() > 256
        || template.chars().any(char::is_control)
        || template.contains("..")
    {
        return Err(
            "naming_template must be 1 to 256 non-control characters and must not contain '..'",
        );
    }
    Ok(())
}

/// Startup ripping defaults from CLI flags, `RITORNEL_*` environment, and
/// `[ripping]` in `config.toml`, each paired with its origin when set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RippingConfig {
    pub output_dir: Option<(PathBuf, Origin)>,
    pub rip_mode: Option<(DiscRipMode, Origin)>,
    pub output_format: Option<(DiscOutputFormat, Origin)>,
    pub flac_compression: Option<(DiscFlacCompression, Origin)>,
    pub gap_mode: Option<(DiscGapMode, Origin)>,
    pub compute_replaygain: Option<(bool, Origin)>,
    pub deemphasize: Option<(bool, Origin)>,
    pub write_cue: Option<(bool, Origin)>,
    pub write_log: Option<(bool, Origin)>,
    pub strict_edges: Option<(bool, Origin)>,
    pub auto_lookup: Option<(bool, Origin)>,
    pub eject_after_rip: Option<(bool, Origin)>,
    pub naming_template: Option<(String, Origin)>,
}

/// The settings a run uses, each already resolved.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settings {
    pub(crate) external_players: Vec<url::Url>,
    pub(crate) transcode: TranscodeConfig,
    /// The least severe level that is logged. `info` unless set.
    pub(crate) log_level: Level,
    /// Where the server listens.
    pub(crate) listen: Listen,
    /// The folder backups are written to: an absolute path outside the
    /// data directory. With none there is no backup.
    pub(crate) backup_dir: Option<PathBuf>,
    /// The folder CDs are ripped into, as an absolute path. With none it is a
    /// folder of its own in the person's music folder.
    pub(crate) rips_dir: Option<PathBuf>,
    /// Startup ripping overrides from flags, environment, and `[ripping]`.
    pub(crate) ripping: RippingConfig,
    /// What the server is called, in place of the name it has stored,
    /// at every start. With none the stored name stands.
    pub(crate) name: Option<String>,
    /// The most a satellite's cache of masters pulled from its hub holds,
    /// in bytes. With none it is the default.
    pub(crate) cache_bytes: Option<u64>,
    /// How the player's `0..=1` volume maps to linear output amplitude.
    pub(crate) volume_curve: VolumeCurve,
    /// Whether the run leaves this machine's mounted volumes and USB
    /// players alone: none is watched, listed or synced to.
    pub(crate) no_volumes: bool,
    /// Whether the run's player stays out of the system's media session:
    /// Now Playing and the media keys on macOS, MPRIS on Linux, and the
    /// media transport controls on Windows.
    pub(crate) no_media_session: bool,
    pub(crate) no_watch: bool,
    pub(crate) lookups: Lookups,
    pub(crate) identification: Identification,
    pub(crate) artwork: crate::ArtworkRun,
    pub(crate) musicbrainz: MusicBrainzServer,
    /// Where each was given.
    pub(crate) origins: Origins,
}

/// Where each setting of a run was given: none for one left at its
/// default. `server.settings` reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Origins {
    pub transcode_workers: Option<Origin>,
    pub transcode_cache_budget: Option<Origin>,
    pub transcode_profiles: Option<Origin>,
    pub log_level: Option<Origin>,
    pub listen: Option<Origin>,
    pub backup_dir: Option<Origin>,
    pub name: Option<Origin>,
    pub cache_budget: Option<Origin>,
    /// Whether the hub looks anything up by itself.
    pub lookups_enabled: Option<Origin>,
    pub lookups_musicbrainz: Option<Origin>,
    pub lookups_discogs: Option<Origin>,
    pub lookups_coverartarchive: Option<Origin>,
    pub lookups_itunes: Option<Origin>,
    /// Whether iTunes is also searched by names.
    pub lookups_itunes_names: Option<Origin>,
    pub lookups_fanarttv: Option<Origin>,
    pub lookups_theaudiodb: Option<Origin>,
    pub lookups_wikimedia: Option<Origin>,
    pub musicbrainz_url: Option<Origin>,
}

/// The settings given on the command line.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags {
    pub(crate) transcode_workers: Option<String>,
    pub(crate) transcode_cache_budget: Option<String>,
    pub(crate) transcode_profiles: Option<String>,
    pub(crate) log_level: Option<String>,
    pub(crate) listen: Option<String>,
    pub(crate) backup_dir: Option<String>,
    pub(crate) rips_dir: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) cache_budget: Option<String>,
    pub(crate) volume_curve: Option<String>,
    pub(crate) no_volumes: bool,
    pub(crate) no_media_session: bool,
    pub(crate) no_watch: bool,
    pub(crate) no_lookups: bool,
}

/// `config.toml`. A key it does not know is refused, so a misspelt setting
/// is noticed and not silently ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    external_players: Vec<ManualPlayer>,
    transcode_workers: Option<u32>,
    transcode_cache_budget: Option<String>,
    #[cfg(feature = "transcode")]
    transcode_profiles: Option<std::collections::BTreeMap<String, ritornel_transcode::Profile>>,
    #[cfg(not(feature = "transcode"))]
    transcode_profiles: Option<serde_json::Value>,
    log_level: Option<String>,
    listen: Option<String>,
    backup_dir: Option<String>,
    rips_dir: Option<String>,
    name: Option<String>,
    cache_budget: Option<String>,
    volume_curve: Option<String>,
    #[serde(default)]
    lookups: LookupsFile,
    #[serde(default)]
    identification: IdentificationFile,
    #[serde(default)]
    artwork: crate::covers::PolicyChanges,
    #[serde(default)]
    musicbrainz: MusicBrainzFile,
    #[serde(default)]
    ripping: RippingFile,
}

/// `[ripping]` defaults in `config.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RippingFile {
    output_dir: Option<String>,
    rip_mode: Option<DiscRipMode>,
    output_format: Option<DiscOutputFormat>,
    flac_compression: Option<DiscFlacCompression>,
    gap_mode: Option<DiscGapMode>,
    compute_replaygain: Option<bool>,
    deemphasize: Option<bool>,
    write_cue: Option<bool>,
    write_log: Option<bool>,
    strict_edges: Option<bool>,
    auto_lookup: Option<bool>,
    eject_after_rip: Option<bool>,
    naming_template: Option<String>,
}

/// Each is on unless it says otherwise.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupsFile {
    enabled: Option<bool>,
    musicbrainz: Option<bool>,
    discogs: Option<bool>,
    coverartarchive: Option<bool>,
    itunes: Option<bool>,
    itunes_names: Option<bool>,
    fanarttv: Option<bool>,
    theaudiodb: Option<bool>,
    wikimedia: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentificationFile {
    /// What differs from the shipped policy: a table for the limits of the fit
    /// test, and one for each step by its kind.
    #[serde(default)]
    policy: toml::Table,
}

/// Each value is of any type here, so that one of a wrong type is refused by
/// its name.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct MusicBrainzFile {
    url: Option<toml::Value>,
    pace_ms: Option<toml::Value>,
}

impl MusicBrainzFile {
    fn server(&self) -> Result<MusicBrainzServer, ConfigError> {
        let refused = |why: String| ConfigError::MusicBrainz(why);
        let url = self.url.as_ref().map(|url| {
            let text = url.as_str();
            text.ok_or_else(|| refused("url must be text".to_owned()))
        });
        let pace_ms = self.pace_ms.as_ref().map(|pace_ms| {
            let whole = pace_ms.as_integer().and_then(|n| u32::try_from(n).ok());
            whole.ok_or_else(|| {
                let most = u32::MAX;
                refused(format!("pace_ms must be a whole number from 0 to {most}"))
            })
        });
        MusicBrainzServer::new(url.transpose()?, pace_ms.transpose()?)
            .map_err(|error| refused(error.to_string()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualPlayer {
    url: Option<String>,
    host: Option<String>,
    port: Option<u16>,
}

impl ManualPlayer {
    fn location(self) -> Result<url::Url, ConfigError> {
        let invalid = || ConfigError::ExternalPlayer;
        let url = match (self.url, self.host, self.port) {
            (Some(url), None, None) => url::Url::parse(&url).map_err(|_| invalid())?,
            (None, Some(host), port) => {
                let host = host
                    .parse::<IpAddr>()
                    .map(|ip| match ip {
                        IpAddr::V4(ip) => url::Host::Ipv4(ip),
                        IpAddr::V6(ip) => url::Host::Ipv6(ip),
                    })
                    .or_else(|_| url::Host::parse(&host))
                    .map_err(|_| invalid())?;
                if host.to_string().is_empty() {
                    return Err(invalid());
                }
                url::Url::parse(&format!(
                    "http://{host}:{}/description.xml",
                    port.unwrap_or(49152)
                ))
                .map_err(|_| invalid())?
            }
            _ => return Err(invalid()),
        };
        if url.scheme() != "http"
            || url.host().is_none()
            || url.password().is_some()
            || !url.username().is_empty()
            || url.fragment().is_some()
            || url.port() == Some(0)
            || url.host().is_some_and(|host| match host {
                url::Host::Ipv4(ip) => !Listen::private_on_port(0).admits(ip.into()),
                url::Host::Ipv6(ip) => !Listen::private_on_port(0).admits(ip.into()),
                url::Host::Domain(_) => false,
            })
        {
            return Err(invalid());
        }
        Ok(url)
    }
}

/// Where a setting's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The command line.
    Flag,
    /// A `RITORNEL_*` environment variable.
    Environment,
    /// `config.toml`.
    File,
}

impl Origin {
    /// What a message calls the place a setting was given, by the
    /// setting's three names.
    fn place(self, flag: &'static str, variable: &'static str, key: &'static str) -> String {
        match self {
            Self::Flag => flag.to_owned(),
            Self::Environment => variable.to_owned(),
            Self::File => format!("{key} in config.toml"),
        }
    }
}

/// A setting the server cannot use.
#[derive(Debug)]
pub enum ConfigError {
    ExternalPlayer,
    Transcode(String),
    /// `config.toml` is not TOML, or holds a key that is not a setting.
    File(toml::de::Error),
    /// The log level is not one of the five.
    LogLevel(Origin),
    /// The listen address is not 127.0.0.1 and a port, or private and a
    /// port.
    Listen(Origin),
    /// The backup folder is not an absolute path.
    BackupRelative(Origin),
    /// The folder for rips is not an absolute path.
    RipsRelative(Origin),
    /// A setting under `[ripping]` is invalid.
    Ripping(String),
    /// The backup folder is the data directory or inside it, where a
    /// backup would be lost with what it copies.
    BackupInside(Origin),
    /// The name is empty, too long, or holds a control character.
    Name(Origin),
    /// The cache budget is not a whole number of MiB or GiB above 0.
    CacheBudget(Origin),
    /// The volume curve is not `cubic` or `log`.
    VolumeCurve(Origin),
    /// The policy of this section cannot be used.
    Policy(&'static str, PolicyError),
    /// The MusicBrainz server cannot be asked, or not as fast. This says why,
    /// from the name of the setting at fault.
    MusicBrainz(String),
    /// A switch's environment variable, named here, is not `1`, `true`,
    /// `0` or `false`.
    Switch(&'static str),
    /// A `v0.1` environment variable, named first, is set; the second
    /// replaced it.
    Renamed(&'static str, &'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalPlayer => f.write_str("each external_players entry needs an http URL on the LAN or a host and optional nonzero port"),
            Self::Transcode(message) => f.write_str(message),
            Self::File(error) => write!(f, "config.toml: {}", error.message()),
            Self::LogLevel(origin) => write!(
                f,
                "{} must be error, warn, info, debug or trace",
                origin.place("--log-level", LOG_LEVEL_VAR, "log_level")
            ),
            Self::Listen(origin) => write!(
                f,
                "{} must be 127.0.0.1 and a port, such as 127.0.0.1:{DEFAULT_PORT}, or private \
                 and a port, such as private:{DEFAULT_PORT}: the server listens on loopback or \
                 the private network only",
                origin.place("--listen", LISTEN_VAR, "listen")
            ),
            Self::RipsRelative(origin) => write!(
                f,
                "{} is not an absolute path to a folder",
                origin.place("--rips-dir", RIPS_DIR_VAR, "rips_dir")
            ),
            Self::Ripping(why) => write!(f, "config.toml: ripping.{why}"),
            Self::BackupRelative(origin) => write!(
                f,
                "{} must be an absolute path",
                origin.place("--backup-dir", BACKUP_DIR_VAR, "backup_dir")
            ),
            Self::BackupInside(origin) => write!(
                f,
                "{} must be outside the data directory: a backup beside what it copies is lost \
                 with it",
                origin.place("--backup-dir", BACKUP_DIR_VAR, "backup_dir")
            ),
            Self::Name(origin) => write!(
                f,
                "{} must be 1 to {MAX_CLIENT_TEXT} characters with no control characters",
                origin.place("--name", NAME_VAR, "name")
            ),
            Self::CacheBudget(origin) => write!(
                f,
                "{} must be a whole number of MiB or GiB above 0, such as 512 MiB or 8 GiB",
                origin.place("--cache-budget", CACHE_BUDGET_VAR, "cache_budget")
            ),
            Self::VolumeCurve(origin) => write!(
                f,
                "{} must be cubic or log",
                origin.place("--volume-curve", VOLUME_CURVE_VAR, "volume_curve")
            ),
            Self::Policy(section, error) => write!(f, "{section} in config.toml: {error}"),
            Self::MusicBrainz(why) => write!(f, "config.toml: musicbrainz.{why}"),
            Self::Switch(variable) => write!(f, "{variable} must be 1, true, 0 or false"),
            Self::Renamed(old, new) => write!(f, "{old} is no longer read: set {new} instead"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::File(error) => Some(error),
            Self::Policy(_, error) => Some(error),
            Self::ExternalPlayer
            | Self::Transcode(_)
            | Self::LogLevel(_)
            | Self::Listen(_)
            | Self::BackupRelative(_)
            | Self::RipsRelative(_)
            | Self::Ripping(_)
            | Self::BackupInside(_)
            | Self::Name(_)
            | Self::CacheBudget(_)
            | Self::VolumeCurve(_)
            | Self::MusicBrainz(_)
            | Self::Switch(_)
            | Self::Renamed(..) => None,
        }
    }
}

fn has_credential_marker(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    ["SCROBL_API", "API_KEY", "API_SECRET", "SESSION_KEY"]
        .iter()
        .any(|marker| upper.contains(marker))
}

fn contains_credential_marker(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(s) => has_credential_marker(s),
        toml::Value::Array(items) => items.iter().any(contains_credential_marker),
        toml::Value::Table(map) => map
            .iter()
            .any(|(k, v)| has_credential_marker(k) || contains_credential_marker(v)),
        _ => false,
    }
}

/// Whether `config.toml` may be copied verbatim into a backup: `Some(true)` if
/// valid, non-empty, and free of Last.fm credential markers in raw text or
/// decoded TOML keys/strings; `Some(false)` if empty; `None` to omit.
pub(crate) fn allows_backup_copy(root: &Path, text: &str) -> Option<bool> {
    if has_credential_marker(text) {
        return None;
    }
    resolve(root, &Flags::default(), &|_| None, Some(text)).ok()?;
    let parsed: toml::Value = toml::from_str(text).ok()?;
    if contains_credential_marker(&parsed) {
        return None;
    }
    Some(parsed.as_table().is_some_and(|t| !t.is_empty()))
}

/// Reads `config.toml` in the data directory `root`, if there is one, and
/// resolves every setting.
pub(crate) fn load(root: &Path, flags: &Flags, env: Env<'_>) -> Result<Settings, Error> {
    let path = root.join("config.toml");
    let file = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error("read", &path)(error)),
    };
    Ok(resolve(root, flags, env, file.as_deref())?)
}

/// Resolves every setting from the flags, the environment and the text of
/// `config.toml`. The file is checked whole even when nothing is taken from
/// it.
fn resolve(
    root: &Path,
    flags: &Flags,
    env: Env<'_>,
    file: Option<&str>,
) -> Result<Settings, ConfigError> {
    let mut file: File = file
        .map(toml::from_str)
        .transpose()
        .map_err(ConfigError::File)?
        .unwrap_or_default();

    for (old, new) in [
        ("RITORNEL_CACHE_SIZE", CACHE_BUDGET_VAR),
        (
            "RITORNEL_TRANSCODE_CACHE_SIZE",
            "RITORNEL_TRANSCODE_CACHE_BUDGET",
        ),
    ] {
        if env(old).is_some() {
            return Err(ConfigError::Renamed(old, new));
        }
    }
    let mut origins = Origins::default();
    let transcode = transcode_settings(flags, &mut file, &mut origins, env)?;
    let log_level = match chosen(
        flags.log_level.as_deref(),
        env(LOG_LEVEL_VAR),
        file.log_level,
    ) {
        Some((text, origin)) => {
            origins.log_level = Some(origin);
            level(text.as_deref(), origin)?
        }
        None => Level::INFO,
    };
    let listen = match chosen(flags.listen.as_deref(), env(LISTEN_VAR), file.listen) {
        Some((text, origin)) => {
            origins.listen = Some(origin);
            text.as_deref()
                .and_then(Listen::parse)
                .ok_or(ConfigError::Listen(origin))?
        }
        None => Listen::DEFAULT,
    };
    let backup_dir = match chosen(
        flags.backup_dir.as_deref(),
        env(BACKUP_DIR_VAR),
        file.backup_dir,
    ) {
        Some((text, origin)) => {
            origins.backup_dir = Some(origin);
            Some(backup_dir(root, text, origin)?)
        }
        None => None,
    };
    let file_rips_dir = file.ripping.output_dir.or(file.rips_dir);
    let rips_dir_with_origin =
        match chosen(flags.rips_dir.as_deref(), env(RIPS_DIR_VAR), file_rips_dir) {
            Some((text, origin)) => {
                let path = text
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or(ConfigError::RipsRelative(origin))?;
                Some((path, origin))
            }
            None => None,
        };
    let rips_dir = rips_dir_with_origin.as_ref().map(|(path, _)| path.clone());
    if let Some(ref template) = file.ripping.naming_template {
        validate_naming_template(template).map_err(|why| ConfigError::Ripping(why.to_owned()))?;
    }
    fn from_file<T>(opt: Option<T>) -> Option<(T, Origin)> {
        opt.map(|v| (v, Origin::File))
    }
    let ripping = RippingConfig {
        output_dir: rips_dir_with_origin,
        rip_mode: from_file(file.ripping.rip_mode),
        output_format: from_file(file.ripping.output_format),
        flac_compression: from_file(file.ripping.flac_compression),
        gap_mode: from_file(file.ripping.gap_mode),
        compute_replaygain: from_file(file.ripping.compute_replaygain),
        deemphasize: from_file(file.ripping.deemphasize),
        write_cue: from_file(file.ripping.write_cue),
        write_log: from_file(file.ripping.write_log),
        strict_edges: from_file(file.ripping.strict_edges),
        auto_lookup: from_file(file.ripping.auto_lookup),
        eject_after_rip: from_file(file.ripping.eject_after_rip),
        naming_template: from_file(file.ripping.naming_template),
    };
    let name = match chosen(flags.name.as_deref(), env(NAME_VAR), file.name) {
        Some((text, origin)) => {
            origins.name = Some(origin);
            Some(name(text, origin)?)
        }
        None => None,
    };
    let cache_bytes = match chosen(
        flags.cache_budget.as_deref(),
        env(CACHE_BUDGET_VAR),
        file.cache_budget,
    ) {
        Some((text, origin)) => {
            origins.cache_budget = Some(origin);
            Some(
                text.as_deref()
                    .and_then(bytes)
                    .ok_or(ConfigError::CacheBudget(origin))?,
            )
        }
        None => None,
    };
    let volume_curve = match chosen(
        flags.volume_curve.as_deref(),
        env(VOLUME_CURVE_VAR),
        file.volume_curve,
    ) {
        Some((text, origin)) => volume_curve(text.as_deref(), origin)?,
        None => VolumeCurve::default(),
    };
    let no_volumes = switch(flags.no_volumes, env(NO_VOLUMES_VAR), NO_VOLUMES_VAR)?;
    let no_media_session = switch(
        flags.no_media_session,
        env(NO_MEDIA_SESSION_VAR),
        NO_MEDIA_SESSION_VAR,
    )?;
    let no_lookups = switch(flags.no_lookups, env(NO_LOOKUPS_VAR), NO_LOOKUPS_VAR)?;
    let in_file = |is_there: bool| is_there.then_some(Origin::File);
    origins.lookups_enabled = match (flags.no_lookups, no_lookups) {
        (true, _) => Some(Origin::Flag),
        (false, true) => Some(Origin::Environment),
        (false, false) => in_file(file.lookups.enabled.is_some()),
    };
    origins.lookups_musicbrainz = in_file(file.lookups.musicbrainz.is_some());
    origins.lookups_discogs = in_file(file.lookups.discogs.is_some());
    origins.lookups_coverartarchive = in_file(file.lookups.coverartarchive.is_some());
    origins.lookups_itunes = in_file(file.lookups.itunes.is_some());
    origins.lookups_itunes_names = in_file(file.lookups.itunes_names.is_some());
    origins.lookups_fanarttv = in_file(file.lookups.fanarttv.is_some());
    origins.lookups_theaudiodb = in_file(file.lookups.theaudiodb.is_some());
    origins.lookups_wikimedia = in_file(file.lookups.wikimedia.is_some());
    origins.musicbrainz_url = in_file(file.musicbrainz.url.is_some());
    let lookups = Lookups {
        enabled: file.lookups.enabled.unwrap_or(true) && !no_lookups,
        musicbrainz: file.lookups.musicbrainz.unwrap_or(true),
        discogs: file.lookups.discogs.unwrap_or(true),
        coverartarchive: file.lookups.coverartarchive.unwrap_or(true),
        itunes: file.lookups.itunes.unwrap_or(true),
        itunes_names: file.lookups.itunes_names.unwrap_or(true),
        fanarttv: file.lookups.fanarttv.unwrap_or(true),
        theaudiodb: file.lookups.theaudiodb.unwrap_or(true),
        wikimedia: file.lookups.wikimedia.unwrap_or(true),
    };
    let identification = Identification {
        policy: file.identification.policy,
    };
    // One that cannot be used is refused before anything is opened.
    identification.policy()?;
    let artwork = crate::ArtworkRun::new(file.artwork);
    artwork.policies()?;
    Ok(Settings {
        external_players: file
            .external_players
            .into_iter()
            .map(ManualPlayer::location)
            .collect::<Result<_, _>>()?,
        transcode,
        log_level,
        listen,
        backup_dir,
        rips_dir,
        ripping,
        name,
        cache_bytes,
        volume_curve,
        no_volumes,
        no_media_session,
        no_watch: switch(flags.no_watch, env(NO_WATCH_VAR), NO_WATCH_VAR)?,
        lookups,
        identification,
        artwork,
        musicbrainz: file.musicbrainz.server()?,
        origins,
    })
}

/// A switch for one run: on when its flag is given, or when its variable is
/// `1` or `true`. It has no place in `config.toml`, which describes the
/// server and not a run of it. A variable that is empty, `0` or `false`
/// leaves it off, and any other value is refused rather than guessed at.
fn switch(flag: bool, variable: Option<OsString>, name: &'static str) -> Result<bool, ConfigError> {
    let Some(variable) = variable.filter(|_| !flag) else {
        return Ok(flag);
    };
    match variable.to_str().map(str::to_ascii_lowercase).as_deref() {
        Some("" | "0" | "false") => Ok(false),
        Some("1" | "true") => Ok(true),
        _ => Err(ConfigError::Switch(name)),
    }
}

#[cfg(feature = "transcode")]
fn transcode_settings(
    flags: &Flags,
    file: &mut File,
    origins: &mut Origins,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<TranscodeConfig, ConfigError> {
    let mut transcode = TranscodeConfig::default();
    if let Some((text, origin)) = chosen(
        flags.transcode_cache_budget.as_deref(),
        env("RITORNEL_TRANSCODE_CACHE_BUDGET"),
        file.transcode_cache_budget.take(),
    ) {
        transcode.budget = text.as_deref().and_then(bytes).ok_or_else(|| {
            ConfigError::Transcode(format!(
                "{}: cache budget must be a positive whole number of MiB or GiB",
                origin.place(
                    "--transcode-cache-budget",
                    "RITORNEL_TRANSCODE_CACHE_BUDGET",
                    "transcode_cache_budget"
                )
            ))
        })?;
        origins.transcode_cache_budget = Some(origin);
    }
    if let Some((text, origin)) = chosen(
        flags.transcode_workers.as_deref(),
        env("RITORNEL_TRANSCODE_WORKERS"),
        file.transcode_workers.take().map(|n| n.to_string()),
    ) {
        transcode.workers = text
            .and_then(|s| s.parse::<std::num::NonZeroUsize>().ok())
            .filter(|n| n.get() <= 1024)
            .ok_or_else(|| {
                ConfigError::Transcode(format!(
                    "{}: worker count must be 1 to 1024",
                    origin.place(
                        "--transcode-workers",
                        "RITORNEL_TRANSCODE_WORKERS",
                        "transcode_workers"
                    )
                ))
            })?;
        origins.transcode_workers = Some(origin);
    }
    let profiles = if let Some((text, origin)) = chosen(
        flags.transcode_profiles.as_deref(),
        env("RITORNEL_TRANSCODE_PROFILES"),
        None,
    ) {
        origins.transcode_profiles = Some(origin);
        Some(
            serde_json::from_str(&text.unwrap_or_default()).map_err(|e| {
                ConfigError::Transcode(format!(
                    "{}: invalid profiles JSON: {e}",
                    origin.place(
                        "--transcode-profiles",
                        "RITORNEL_TRANSCODE_PROFILES",
                        "transcode_profiles"
                    )
                ))
            })?,
        )
    } else {
        let profiles = file.transcode_profiles.take();
        origins.transcode_profiles = profiles.as_ref().map(|_| Origin::File);
        profiles
    };
    if let (Some(profiles), Some(origin)) = (profiles, origins.transcode_profiles) {
        let source = origin.place(
            "--transcode-profiles",
            "RITORNEL_TRANSCODE_PROFILES",
            "transcode_profiles",
        );
        for (name, profile) in profiles {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(ConfigError::Transcode(format!(
                    "{source}: profile names must contain 1 to 64 letters, digits, hyphens \
                     or underscores"
                )));
            }
            profile.validate().map_err(|e| {
                ConfigError::Transcode(format!("{source}: transcode profile {name}: {e}"))
            })?;
            transcode.profiles.insert(name, profile);
        }
    }
    Ok(transcode)
}

#[cfg(not(feature = "transcode"))]
fn transcode_settings(
    flags: &Flags,
    file: &mut File,
    _origins: &mut Origins,
    _env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<TranscodeConfig, ConfigError> {
    // Accept transcode flags and config.toml keys when transcoding is compiled out.
    let _ = (
        &flags.transcode_cache_budget,
        &flags.transcode_workers,
        &flags.transcode_profiles,
        &file.transcode_cache_budget,
        &file.transcode_workers,
        &file.transcode_profiles,
    );
    Ok(TranscodeConfig)
}

/// A size such as `512 MiB` or `8GiB`, in bytes: a whole number above 0 and
/// a unit, either case, with or without a space between.
fn bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = text.split_at(digits);
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "mib" => 20,
        "gib" => 30,
        _ => return None,
    };
    let number: u64 = number.parse().ok().filter(|number| *number > 0)?;
    // Every number of the contract fits in 53 bits, and the size is one.
    number
        .checked_mul(1 << shift)
        .filter(|bytes| *bytes < 1 << 53)
}

/// The server's name, without the spaces around it: some text, no longer
/// than a client's name may be, with no control character in it.
fn name(text: Option<String>, origin: Origin) -> Result<String, ConfigError> {
    let text = text.ok_or(ConfigError::Name(origin))?;
    let name = text.trim();
    if name.is_empty()
        || name.chars().count() > MAX_CLIENT_TEXT
        || name.chars().any(char::is_control)
    {
        return Err(ConfigError::Name(origin));
    }
    Ok(name.to_owned())
}

/// The backup folder, which must be an absolute path and outside the data
/// directory `root`, as the system resolves each
/// ([`crate::backup::is_inside`]), so a link to the data directory is
/// inside it too. The folder need not be there yet: a disk that is not
/// connected is found out when a backup is taken, and said in the status,
/// and the folder is asked again then.
fn backup_dir(root: &Path, text: Option<String>, origin: Origin) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(text.ok_or(ConfigError::BackupRelative(origin))?);
    if !path.is_absolute() {
        return Err(ConfigError::BackupRelative(origin));
    }
    if crate::backup::is_inside(&path, root) {
        return Err(ConfigError::BackupInside(origin));
    }
    Ok(path)
}

/// The value of a setting from the first place that gives one, and which
/// place that was. The text is `None` if the environment held something
/// that is not text. An empty variable counts as unset.
fn chosen(
    flag: Option<&str>,
    variable: Option<OsString>,
    file: Option<String>,
) -> Option<(Option<String>, Origin)> {
    let variable = variable.filter(|value| !value.is_empty());
    if let Some(flag) = flag {
        Some((Some(flag.to_owned()), Origin::Flag))
    } else if let Some(variable) = variable {
        Some((variable.into_string().ok(), Origin::Environment))
    } else {
        file.map(|setting| (Some(setting), Origin::File))
    }
}

fn level(text: Option<&str>, origin: Origin) -> Result<Level, ConfigError> {
    match text.map(str::to_ascii_lowercase).as_deref() {
        Some("error") => Ok(Level::ERROR),
        Some("warn") => Ok(Level::WARN),
        Some("info") => Ok(Level::INFO),
        Some("debug") => Ok(Level::DEBUG),
        Some("trace") => Ok(Level::TRACE),
        _ => Err(ConfigError::LogLevel(origin)),
    }
}

fn volume_curve(text: Option<&str>, origin: Origin) -> Result<VolumeCurve, ConfigError> {
    match text.map(str::to_ascii_lowercase).as_deref() {
        Some("cubic") => Ok(VolumeCurve::Cubic),
        Some("log") => Ok(VolumeCurve::Log),
        _ => Err(ConfigError::VolumeCurve(origin)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, env};

    const FILE: &str = "log_level = \"warn\"\n";

    /// A data directory the tests' settings are resolved for. Nothing is
    /// made there.
    const ROOT: &str = if cfg!(windows) {
        r"C:\ritornel-config-test\data"
    } else {
        "/ritornel-config-test/data"
    };

    fn flags(log_level: Option<&str>, listen: Option<&str>) -> Flags {
        Flags {
            log_level: log_level.map(str::to_owned),
            listen: listen.map(str::to_owned),
            ..Flags::default()
        }
    }

    fn log_level(flag: Option<&str>, variable: Option<&str>, file: Option<&str>) -> Level {
        let variables: Vec<_> = variable
            .map(|value| (LOG_LEVEL_VAR, value))
            .into_iter()
            .collect();
        resolve(Path::new(ROOT), &flags(flag, None), &env(&variables), file)
            .unwrap()
            .log_level
    }

    fn listen(
        flag: Option<&str>,
        variable: Option<&str>,
        file: Option<&str>,
    ) -> Result<Listen, String> {
        let variables: Vec<_> = variable
            .map(|value| (LISTEN_VAR, value))
            .into_iter()
            .collect();
        resolve(Path::new(ROOT), &flags(None, flag), &env(&variables), file)
            .map(|settings| settings.listen)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_flag_beats_the_environment_which_beats_the_file_which_beats_the_default() {
        assert_eq!(
            log_level(Some("trace"), Some("debug"), Some(FILE)),
            Level::TRACE
        );
        assert_eq!(log_level(None, Some("debug"), Some(FILE)), Level::DEBUG);
        assert_eq!(log_level(None, None, Some(FILE)), Level::WARN);
        assert_eq!(log_level(None, None, None), Level::INFO);
        assert_eq!(log_level(None, None, Some("")), Level::INFO);
        // Each source also wins over everything below it when the ones
        // between are missing.
        assert_eq!(log_level(Some("trace"), None, Some(FILE)), Level::TRACE);
        assert_eq!(log_level(Some("trace"), None, None), Level::TRACE);
        assert_eq!(log_level(None, Some("debug"), None), Level::DEBUG);
    }

    #[test]
    fn an_empty_variable_counts_as_unset_and_case_does_not_matter() {
        assert_eq!(log_level(None, Some(""), Some(FILE)), Level::WARN);
        assert_eq!(log_level(None, Some("ERROR"), None), Level::ERROR);
    }

    #[test]
    fn a_bad_level_is_refused_and_the_message_says_where_it_was_set() {
        let message = |flag, variable: Option<&str>, file| {
            let variables: Vec<_> = variable
                .map(|value| (LOG_LEVEL_VAR, value))
                .into_iter()
                .collect();
            resolve(Path::new(ROOT), &flags(flag, None), &env(&variables), file)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            message(Some("loud"), None, None),
            "--log-level must be error, warn, info, debug or trace"
        );
        assert_eq!(
            message(None, Some("loud"), None),
            "RITORNEL_LOG_LEVEL must be error, warn, info, debug or trace"
        );
        assert_eq!(
            message(None, None, Some("log_level = \"loud\"")),
            "log_level in config.toml must be error, warn, info, debug or trace"
        );
    }

    #[test]
    fn a_file_that_is_wrong_is_refused_even_when_a_flag_would_win() {
        for file in ["log_levle = \"warn\"", "log_level = 3", "not toml at all ["] {
            let refused = resolve(
                Path::new(ROOT),
                &flags(Some("info"), None),
                &env(&[]),
                Some(file),
            );
            assert!(
                matches!(refused, Err(ConfigError::File(_))),
                "{file}: {refused:?}"
            );
        }
        let message = resolve(
            Path::new(ROOT),
            &Flags::default(),
            &env(&[]),
            Some("cache_dir = \"/big/disk\""),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.starts_with("config.toml: unknown field `cache_dir`"),
            "{message}"
        );
    }

    #[test]
    fn the_listen_address_follows_the_same_order_and_defaults_to_the_fixed_port() {
        const FILE: &str = "listen = \"127.0.0.1:5001\"\n";
        let on = |port| Ok(Listen::on_port(port));
        assert_eq!(
            listen(Some("127.0.0.1:5003"), Some("127.0.0.1:5002"), Some(FILE)),
            on(5003)
        );
        assert_eq!(listen(None, Some("127.0.0.1:5002"), Some(FILE)), on(5002));
        assert_eq!(listen(None, None, Some(FILE)), on(5001));
        assert_eq!(listen(None, Some(""), Some(FILE)), on(5001));
        assert_eq!(listen(None, None, None), Ok(Listen::DEFAULT));
        // Port 0 asks the system for a port.
        assert_eq!(listen(Some("127.0.0.1:0"), None, None), on(0));
    }

    #[test]
    fn the_default_falls_back_to_a_port_the_system_picks_and_a_chosen_port_does_not() {
        assert_eq!(Listen::DEFAULT.address().to_string(), "127.0.0.1:4747");
        assert_eq!(
            Listen::DEFAULT.fallback().unwrap().to_string(),
            "127.0.0.1:0"
        );
        assert_eq!(
            Listen::on_port(4747).address().to_string(),
            "127.0.0.1:4747"
        );
        assert_eq!(Listen::on_port(4747).fallback(), None);
    }

    #[test]
    fn anything_but_loopback_is_refused_and_the_message_says_where_it_was_set() {
        for wrong in [
            "0.0.0.0:4747",
            "192.168.1.20:4747",
            "[::1]:4747",
            "[::]:4747",
            "127.0.0.2:4747",
            "localhost:4747",
            "127.0.0.1",
            "4747",
            "private",
            "private:",
            "private:http",
            "public:4747",
            "",
        ] {
            assert_eq!(
                listen(Some(wrong), None, None).unwrap_err(),
                "--listen must be 127.0.0.1 and a port, such as 127.0.0.1:4747, or private and \
                 a port, such as private:4747: the server listens on loopback or the private \
                 network only",
                "{wrong}"
            );
        }
        assert!(
            listen(None, Some("0.0.0.0:4747"), None)
                .unwrap_err()
                .starts_with("RITORNEL_LISTEN must be 127.0.0.1 and a port")
        );
        assert!(
            listen(None, None, Some("listen = \"0.0.0.0:4747\""))
                .unwrap_err()
                .starts_with("listen in config.toml must be 127.0.0.1 and a port")
        );
    }

    #[test]
    fn private_listens_on_every_interface_and_admits_only_private_peers() {
        let private = listen(Some("private:4848"), None, None).unwrap();
        assert_eq!(private, Listen::private_on_port(4848));
        assert_eq!(private.address().to_string(), "0.0.0.0:4848");
        assert_eq!(private.fallback(), None);
        assert!(private.is_private() && !Listen::DEFAULT.is_private());
        for peer in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.20",
            "169.254.3.4",
            "100.64.0.1",
            "100.101.7.3",
            "100.127.255.254",
            "::1",
            "fd00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(private.admits(peer.parse().unwrap()), "{peer}");
        }
        for peer in [
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "2001:db8::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!private.admits(peer.parse().unwrap()), "{peer}");
        }
        // On loopback, only loopback.
        assert!(Listen::DEFAULT.admits("127.0.0.1".parse().unwrap()));
        assert!(!Listen::DEFAULT.admits("192.168.1.20".parse().unwrap()));
    }

    fn backup_dir(
        flag: Option<&str>,
        variable: Option<&str>,
        file: Option<&str>,
    ) -> Result<Option<PathBuf>, String> {
        let variables: Vec<_> = variable
            .map(|value| (BACKUP_DIR_VAR, value))
            .into_iter()
            .collect();
        let flags = Flags {
            backup_dir: flag.map(str::to_owned),
            ..Flags::default()
        };
        resolve(Path::new(ROOT), &flags, &env(&variables), file)
            .map(|settings| settings.backup_dir)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn the_backup_folder_is_unset_until_named_and_never_in_the_data_directory() {
        let elsewhere = if cfg!(windows) {
            r"D:\Backups\Ritornel"
        } else {
            "/Volumes/Backups/Ritornel"
        };
        let file = format!("backup_dir = {:?}\n", elsewhere);
        assert_eq!(backup_dir(None, None, None), Ok(None));
        assert_eq!(
            backup_dir(None, None, Some(&file)),
            Ok(Some(PathBuf::from(elsewhere)))
        );
        // The same order as every other setting.
        // A `..` that leads out of it is outside.
        let out = Path::new(ROOT).join("..").join("outside");
        assert_eq!(backup_dir(out.to_str(), None, None), Ok(Some(out.clone())));
        let flag = Path::new(ROOT).with_file_name("by-flag");
        assert_eq!(
            backup_dir(flag.to_str(), Some(elsewhere), Some(&file)),
            Ok(Some(flag.clone()))
        );

        let inside = Path::new(ROOT).join("backups");
        for (given, message) in [
            (
                inside.to_str().unwrap(),
                "--backup-dir must be outside the data directory",
            ),
            (ROOT, "--backup-dir must be outside the data directory"),
            ("backups", "--backup-dir must be an absolute path"),
            (
                &format!("{ROOT}/elsewhere/../backups"),
                "--backup-dir must be outside the data directory",
            ),
        ] {
            let refused = backup_dir(Some(given), None, None).unwrap_err();
            assert!(refused.starts_with(message), "{given}: {refused}");
        }
        assert!(
            backup_dir(None, Some("relative"), None)
                .unwrap_err()
                .starts_with("RITORNEL_BACKUP_DIR must be an absolute path")
        );
        let inside_file = format!("backup_dir = {:?}\n", inside.to_str().unwrap());
        assert!(
            backup_dir(None, None, Some(&inside_file))
                .unwrap_err()
                .starts_with("backup_dir in config.toml must be outside the data directory")
        );
    }

    fn name(
        flag: Option<&str>,
        variable: Option<&str>,
        file: Option<&str>,
    ) -> Result<Option<String>, String> {
        let variables: Vec<_> = variable
            .map(|value| (NAME_VAR, value))
            .into_iter()
            .collect();
        let flags = Flags {
            name: flag.map(str::to_owned),
            ..Flags::default()
        };
        resolve(Path::new(ROOT), &flags, &env(&variables), file)
            .map(|settings| settings.name)
            .map_err(|error| error.to_string())
    }

    fn cache_bytes(
        flag: Option<&str>,
        variable: Option<&str>,
        file: Option<&str>,
    ) -> Result<Option<u64>, String> {
        let variables: Vec<_> = variable
            .map(|value| (CACHE_BUDGET_VAR, value))
            .into_iter()
            .collect();
        let flags = Flags {
            cache_budget: flag.map(str::to_owned),
            ..Flags::default()
        };
        resolve(Path::new(ROOT), &flags, &env(&variables), file)
            .map(|settings| settings.cache_bytes)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn rips_dir_is_an_absolute_path_from_the_flag_first() {
        let rips = |flag: Option<&str>, var: Option<&'static str>| {
            let flags = Flags {
                rips_dir: flag.map(str::to_owned),
                ..Flags::default()
            };
            let vars: Vec<_> = var.map(|value| (RIPS_DIR_VAR, value)).into_iter().collect();
            resolve(Path::new(ROOT), &flags, &env(&vars), None)
                .map(|settings| settings.rips_dir)
                .map_err(|error| error.to_string())
        };
        let music = std::env::temp_dir().join("rips");
        assert_eq!(rips(None, None), Ok(None));
        assert_eq!(rips(music.to_str(), Some("rips")), Ok(Some(music.clone())));
        let refused = rips(None, Some("rips")).unwrap_err();
        assert!(refused.contains("RITORNEL_RIPS_DIR"), "{refused}");
    }

    #[test]
    fn the_cache_budget_follows_the_same_order_in_mib_or_gib() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        const FILE: &str = "cache_budget = \"8 GiB\"\n";
        assert_eq!(cache_bytes(None, None, None), Ok(None));
        assert_eq!(cache_bytes(None, None, Some(FILE)), Ok(Some(8 * GIB)));
        assert_eq!(
            cache_bytes(None, Some("512 MiB"), Some(FILE)),
            Ok(Some(512 * MIB))
        );
        assert_eq!(
            cache_bytes(Some("1gib"), Some("512 MiB"), Some(FILE)),
            Ok(Some(GIB))
        );
        assert_eq!(cache_bytes(Some(" 64MiB "), None, None), Ok(Some(64 * MIB)));
    }

    #[test]
    fn a_cache_budget_that_is_not_a_whole_number_of_mib_or_gib_above_0_is_refused() {
        for wrong in [
            "0 GiB",
            "8",
            "8 GB",
            "8 TiB",
            "1.5 GiB",
            "-1 GiB",
            "GiB",
            "",
            "99999999999 GiB",
        ] {
            assert_eq!(
                cache_bytes(Some(wrong), None, None),
                Err(
                    "--cache-budget must be a whole number of MiB or GiB above 0, such as 512 \
                     MiB or 8 GiB"
                        .to_owned()
                ),
                "{wrong:?}"
            );
        }
        assert!(
            cache_bytes(None, Some("lots"), None)
                .unwrap_err()
                .starts_with("RITORNEL_CACHE_BUDGET must be")
        );
        assert!(
            cache_bytes(None, None, Some("cache_budget = 8"))
                .unwrap_err()
                .starts_with("config.toml:")
        );
    }

    #[test]
    fn old_cache_size_key_is_refused() {
        let error = cache_bytes(None, None, Some("cache_size = \"8 GiB\"\n")).unwrap_err();
        assert!(
            error.starts_with("config.toml: unknown field `cache_size`"),
            "{error}"
        );
    }

    #[test]
    fn old_transcode_cache_size_key_is_refused() {
        let file = "transcode_cache_size = \"8 GiB\"\n";
        let error = cache_bytes(None, None, Some(file)).unwrap_err();
        assert!(
            error.starts_with("config.toml: unknown field `transcode_cache_size`"),
            "{error}"
        );
    }

    #[test]
    fn old_cache_size_variables_stop_the_start() {
        for (old, new) in [
            ("RITORNEL_CACHE_SIZE", "RITORNEL_CACHE_BUDGET"),
            (
                "RITORNEL_TRANSCODE_CACHE_SIZE",
                "RITORNEL_TRANSCODE_CACHE_BUDGET",
            ),
        ] {
            let error = resolve(Path::new(ROOT), &Flags::default(), &env(&[(old, "")]), None)
                .unwrap_err()
                .to_string();
            assert_eq!(error, format!("{old} is no longer read: set {new} instead"));
        }
    }

    #[test]
    fn the_name_follows_the_same_order_and_is_unset_until_given() {
        const FILE: &str = "name = \"Workbench Speakers\"\n";
        let named = |name: &str| Ok(Some(name.to_owned()));
        assert_eq!(name(None, None, None), Ok(None));
        assert_eq!(name(None, None, Some(FILE)), named("Workbench Speakers"));
        assert_eq!(name(None, Some("Porch"), Some(FILE)), named("Porch"));
        assert_eq!(
            name(Some("Attic"), Some("Porch"), Some(FILE)),
            named("Attic")
        );
        assert_eq!(
            name(None, Some(""), Some(FILE)),
            named("Workbench Speakers")
        );
        // The spaces around it are not part of it.
        assert_eq!(name(Some("  Attic \t"), None, None), named("Attic"));
        let longest = "x".repeat(MAX_CLIENT_TEXT);
        assert_eq!(name(Some(&longest), None, None), named(&longest));
    }

    #[test]
    fn a_name_that_is_blank_too_long_or_holds_a_control_character_is_refused() {
        let too_long = "x".repeat(MAX_CLIENT_TEXT + 1);
        for wrong in ["   ", "Two\nLines", "Bell\u{7}", too_long.as_str()] {
            assert_eq!(
                name(Some(wrong), None, None),
                Err(format!(
                    "--name must be 1 to {MAX_CLIENT_TEXT} characters with no control characters"
                )),
                "{wrong:?}"
            );
        }
        assert!(
            name(None, Some("\t"), None)
                .unwrap_err()
                .starts_with("RITORNEL_NAME must be")
        );
        assert!(
            name(None, None, Some("name = \"\""))
                .unwrap_err()
                .starts_with("name in config.toml must be")
        );
    }

    // A link is made differently on each system, and on Windows only with
    // a privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_link_into_the_data_directory_is_inside_it() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(root.join("backups")).unwrap();
        let link = scratch.path().join("looks-elsewhere");
        std::os::unix::fs::symlink(root.join("backups"), &link).unwrap();
        // The link, and a folder not made yet beneath a link to the data
        // directory itself.
        let to_data = scratch.path().join("alias");
        std::os::unix::fs::symlink(&root, &to_data).unwrap();
        for given in [link, to_data.join("later")] {
            let flags = Flags {
                backup_dir: given.to_str().map(str::to_owned),
                ..Flags::default()
            };
            assert!(
                matches!(
                    resolve(&root, &flags, &env(&[]), None),
                    Err(ConfigError::BackupInside(Origin::Flag))
                ),
                "{given:?}"
            );
        }
    }

    #[test]
    fn the_file_is_read_from_the_data_directory_and_may_be_missing() {
        let scratch = Scratch::new();
        let (root, path) = (scratch.path(), scratch.path().join("config.toml"));
        let none = Flags::default();
        assert_eq!(
            load(root, &none, &env(&[])).unwrap(),
            Settings {
                external_players: Vec::new(),
                log_level: Level::INFO,
                listen: Listen::DEFAULT,
                backup_dir: None,
                rips_dir: None,
                ripping: RippingConfig::default(),
                name: None,
                transcode: Default::default(),
                cache_bytes: None,
                volume_curve: VolumeCurve::Cubic,
                no_volumes: false,
                no_media_session: false,
                no_watch: false,
                lookups: Lookups {
                    enabled: true,
                    ..Lookups::default()
                },
                identification: Identification::default(),
                artwork: crate::ArtworkRun::default(),
                musicbrainz: MusicBrainzServer::default(),
                origins: Origins::default(),
            }
        );

        std::fs::write(&path, FILE).unwrap();
        assert_eq!(load(root, &none, &env(&[])).unwrap().log_level, Level::WARN);
        assert_eq!(
            load(root, &none, &env(&[(LOG_LEVEL_VAR, "debug")]))
                .unwrap()
                .log_level,
            Level::DEBUG
        );
    }

    /// The file decides where neither the flag nor its variable says so.
    #[test]
    fn run_without_lookups_wins_over_the_file() {
        let on = |flag: bool, variables: &[(&str, &str)], file: &str| {
            let flags = Flags {
                no_lookups: flag,
                ..Flags::default()
            };
            let resolved = resolve(Path::new(ROOT), &flags, &env(variables), Some(file));
            resolved.unwrap().lookups.enabled
        };
        for (file, by_file) in [
            ("", true),
            ("[lookups]\nenabled = true", true),
            ("[lookups]\nenabled = false", false),
        ] {
            assert!(!on(true, &[], file), "{file}");
            assert!(!on(false, &[(NO_LOOKUPS_VAR, "1")], file), "{file}");
            assert_eq!(on(false, &[(NO_LOOKUPS_VAR, "0")], file), by_file);
            assert_eq!(on(false, &[], file), by_file, "{file}");
        }
    }

    #[test]
    fn identification_is_read_from_the_file() {
        let read = |file: &str| {
            let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
            resolved.map(|settings| settings.identification)
        };
        let shipped = Policy::shipped().unwrap();
        for file in ["", "[identification]"] {
            assert_eq!(read(file).unwrap().policy().unwrap(), shipped);
        }
        let changed = "[identification.policy]\ndisc_id.outcome = \"ask\"";
        let changed = read(changed).unwrap().policy().unwrap();
        let expected = "disc_id.outcome = \"ask\"".parse().unwrap();
        assert_eq!(changed, Policy::effective(&expected).unwrap());
        assert_ne!(changed, shipped);

        let refused = |file: &str| read(file).unwrap_err().to_string();
        assert_eq!(
            refused("[identification.policy.disc_id]\noutcome = \"take\""),
            "identification.policy in config.toml: unknown variant `take`, expected `attach` or \
             `ask`"
        );
        assert_eq!(
            refused("[identification.policy.name_search]"),
            "identification.policy in config.toml: there is no step `name_search` to change"
        );
        assert!(refused("[identification]\nlookups = true").contains("unknown field `lookups`"));
    }

    #[test]
    fn cover_policy_is_read_from_the_file() {
        use ritornel_engine::artwork::{ArtworkPolicy, ArtworkRole};

        let read = |file: &str| {
            let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
            resolved.map(|settings| settings.artwork.policies().unwrap().cover)
        };
        let shipped = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
        for file in ["", "[artwork]", "[artwork.policy]"] {
            assert_eq!(read(file).unwrap(), shipped);
        }
        let changed = read("[artwork.policy]\nitunes.names.on = false").unwrap();
        assert_eq!(changed.rules().count(), shipped.rules().count() - 1);

        let refused = |file: &str| read(file).unwrap_err().to_string();
        assert_eq!(
            refused("[artwork.policy]\nitunes.title.on = false"),
            "artwork.policy in config.toml: `itunes.title` names no rule"
        );
        assert!(refused("[artwork]\nbudget = 1").contains("unknown field `budget`"));
        for wrong in ["1", "\"true\"", "[true]"] {
            let error = refused(&format!("[artwork]\nsuggested_covers = {wrong}"));
            assert!(error.contains("expected a boolean"), "{error}");
        }
        // Each kind of picture has one of its own.
        assert_eq!(
            refused("[artwork.portrait_policy]\nfanarttv = false"),
            "artwork.portrait_policy in config.toml: there is no setting `fanarttv`"
        );
        assert_eq!(
            refused("[artwork.header_policy]\ndiscogs.artists.on = false"),
            "artwork.header_policy in config.toml: `discogs.artists` names no rule"
        );
        assert_eq!(
            refused("[artwork.person_policy]\nfanarttv.on = false"),
            "artwork.person_policy in config.toml: `fanarttv.on` names no rule"
        );
        // Settings outlive the rules that they were written for.
        let before =
            "[artwork.policy]\norder = [\"itunes.names\", \"shop.names\"]\nshop.names.on = true";
        let kept = read(before).unwrap();
        assert_eq!(kept.rules().next().unwrap().source, "itunes");
        assert_eq!(kept.rules().count(), shipped.rules().count());
    }

    #[test]
    fn covers_by_suggested_matches_are_off_unless_the_file_says_so() {
        for (file, is_on) in [
            ("", false),
            ("[artwork]", false),
            ("[artwork]\nsuggested_covers = false", false),
            ("[artwork]\nsuggested_covers = true", true),
        ] {
            let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
            let changes = resolved.unwrap().artwork.changes;
            assert_eq!(changes.suggested_covers, is_on, "{file}");
        }
    }

    /// The order the steps are tried in is a setting as any other. One from before
    /// there was a search by name still holds.
    #[test]
    fn steps_are_tried_in_the_order_that_the_file_gives() {
        let file = "[identification.policy]\norder = [\"toc\", \"disc_id\", \"file_identifier\"]";
        let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
        let policy = resolved.unwrap().identification.policy().unwrap();
        let names: Vec<_> = policy.steps().map(|step| step.name()).collect();
        assert_eq!(names, ["toc", "disc_id", "file_identifier", "search"]);
        let file = "[identification.policy]\nsearch.outcome = \"ask\"";
        let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
        let policy = resolved.unwrap().identification.policy().unwrap();
        let expected = "search.outcome = \"ask\"".parse().unwrap();
        assert_eq!(policy, Policy::effective(&expected).unwrap());
        assert_ne!(policy, Policy::shipped().unwrap());
    }

    #[test]
    fn each_lookup_is_on_unless_the_file_says_otherwise() {
        let read = |file: &str| {
            let file = format!("[lookups]\n{file}");
            let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(&file));
            resolved.map(|settings| settings.lookups)
        };
        let on = Lookups {
            enabled: true,
            musicbrainz: true,
            discogs: true,
            coverartarchive: true,
            itunes: true,
            itunes_names: true,
            fanarttv: true,
            theaudiodb: true,
            wikimedia: true,
        };
        assert_eq!(read("").unwrap(), on);
        type Switch = fn(&mut Lookups) -> &mut bool;
        let switches: [(&str, Switch); 9] = [
            ("enabled", |all| &mut all.enabled),
            ("musicbrainz", |all| &mut all.musicbrainz),
            ("discogs", |all| &mut all.discogs),
            ("coverartarchive", |all| &mut all.coverartarchive),
            ("itunes", |all| &mut all.itunes),
            ("itunes_names", |all| &mut all.itunes_names),
            ("fanarttv", |all| &mut all.fanarttv),
            ("theaudiodb", |all| &mut all.theaudiodb),
            ("wikimedia", |all| &mut all.wikimedia),
        ];
        for (name, switch) in switches {
            assert_eq!(read(&format!("{name} = true")).unwrap(), on, "{name}");
            let mut expected = on;
            *switch(&mut expected) = false;
            assert_eq!(
                read(&format!("{name} = false")).unwrap(),
                expected,
                "{name}"
            );
        }
        let refused = |file: &str| read(file).unwrap_err().to_string();
        assert!(refused("enable = false").contains("unknown field `enable`"));
        assert!(refused("musicbrainz = \"no\"").contains("expected a boolean"));
    }

    fn musicbrainz(file: &str) -> Result<MusicBrainzServer, ConfigError> {
        let file = format!("[musicbrainz]\n{file}");
        let resolved = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(&file));
        resolved.map(|settings| settings.musicbrainz)
    }

    #[cfg(feature = "musicbrainz")]
    #[test]
    fn musicbrainz_server_is_read_from_the_file() {
        assert_eq!(musicbrainz("").unwrap(), MusicBrainzServer::default());
        assert_eq!(
            musicbrainz("url = \"http://mirror.example/ws/2\"\npace_ms = 0").unwrap(),
            MusicBrainzServer::new(Some("http://mirror.example/ws/2"), Some(0)).unwrap()
        );
        for (file, why) in [
            (
                "url = \"http:/ws/2/http://test\"",
                "url must be an http or https address, such as http://mirror.example/ws/2, with \
                 no space, user name, password, query or fragment",
            ),
            (
                "url = \"http://musicbrainz.org/ws/2\"",
                "url must be https for musicbrainz.org",
            ),
            (
                "pace_ms = 999",
                "pace_ms must be 1000 or more for musicbrainz.org",
            ),
        ] {
            assert_eq!(
                musicbrainz(file).unwrap_err().to_string(),
                format!("config.toml: musicbrainz.{why}")
            );
        }
    }

    #[test]
    fn musicbrainz_value_of_a_wrong_type_is_refused_by_name() {
        assert_eq!(
            musicbrainz("url = 5").unwrap_err().to_string(),
            "config.toml: musicbrainz.url must be text"
        );
        for pace in ["-1", "1.5", "\"0\"", "4294967296"] {
            assert_eq!(
                musicbrainz(&format!("pace_ms = {pace}"))
                    .unwrap_err()
                    .to_string(),
                "config.toml: musicbrainz.pace_ms must be a whole number from 0 to 4294967295",
                "{pace}"
            );
        }
        let unknown = musicbrainz("pace = 0").unwrap_err().to_string();
        assert!(unknown.contains("unknown field `pace`"), "{unknown}");
    }

    #[test]
    fn the_listen_setting_is_reported_with_the_port_it_takes_first() {
        use ritornel_contract::{ListenNetwork, ListenOn};
        let on = |network, port| ListenOn { network, port };
        assert_eq!(
            ListenOn::from(Listen::DEFAULT),
            on(ListenNetwork::Loopback, DEFAULT_PORT)
        );
        assert_eq!(
            ListenOn::from(Listen::on_port(0)),
            on(ListenNetwork::Loopback, 0)
        );
        assert_eq!(
            ListenOn::from(Listen::private_on_port(4800)),
            on(ListenNetwork::Private, 4800)
        );
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn transcode_configuration_reports_the_winning_source_for_each_setting() {
        let file = r#"
            transcode_workers = 2
            transcode_cache_budget = "3 MiB"
            [transcode_profiles.travel.target]
            codec = "mp3"
            mode = "v2"
        "#;
        let defaults = Flags::default();
        let vars = [
            ("RITORNEL_TRANSCODE_WORKERS", "3"),
            ("RITORNEL_TRANSCODE_CACHE_BUDGET", "4 MiB"),
            (
                "RITORNEL_TRANSCODE_PROFILES",
                r#"{"travel":{"target":{"codec":"mp3","mode":"v0"}}}"#,
            ),
        ];
        let flags = Flags {
            transcode_workers: Some("4".into()),
            transcode_cache_budget: Some("5 MiB".into()),
            transcode_profiles: Some(r#"{"travel":{"target":{"codec":"flac"}}}"#.into()),
            ..Flags::default()
        };
        use ritornel_transcode::{Mp3, Target};
        for (flags, vars, origin, workers, mib, target) in [
            (
                &defaults,
                &[][..],
                Origin::File,
                2,
                3,
                Target::Mp3 { mode: Mp3::V2 },
            ),
            (
                &defaults,
                vars.as_slice(),
                Origin::Environment,
                3,
                4,
                Target::Mp3 { mode: Mp3::V0 },
            ),
            (&flags, vars.as_slice(), Origin::Flag, 4, 5, Target::Flac {}),
        ] {
            let s = resolve(Path::new(ROOT), flags, &env(vars), Some(file)).unwrap();
            assert_eq!(s.transcode.workers.get(), workers);
            assert_eq!(s.transcode.budget, mib << 20);
            assert_eq!(s.transcode.profiles["travel"].target, target);
            assert!(s.transcode.profiles.contains_key("opus-160"));
            assert_eq!(s.origins.transcode_workers, Some(origin));
            assert_eq!(s.origins.transcode_cache_budget, Some(origin));
            assert_eq!(s.origins.transcode_profiles, Some(origin));
        }
        let s = resolve(Path::new(ROOT), &defaults, &env(&[]), None).unwrap();
        assert_eq!(s.transcode.budget, 10 << 30);
        assert_eq!(s.transcode, TranscodeConfig::default());
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn invalid_transcode_settings_fail_before_listening() {
        for (var, value, expected) in [
            ("RITORNEL_TRANSCODE_CACHE_BUDGET", "0 MiB", "cache budget"),
            ("RITORNEL_TRANSCODE_WORKERS", "0", "worker"),
            ("RITORNEL_TRANSCODE_PROFILES", "[]", "profiles JSON"),
            (
                "RITORNEL_TRANSCODE_PROFILES",
                r#"{"bad name":{"target":{"codec":"flac"}}}"#,
                "profile name",
            ),
            (
                "RITORNEL_TRANSCODE_PROFILES",
                r#"{"bad":{"target":{"codec":"mp3","mode":{"cbr":3}}}}"#,
                "bad: unsupported MP3",
            ),
            (
                "RITORNEL_TRANSCODE_PROFILES",
                r#"{"bad":{"target":{"codec":"flac","typo":3}}}"#,
                "unknown field",
            ),
        ] {
            let error = resolve(
                Path::new(ROOT),
                &Flags::default(),
                &env(&[(var, value)]),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn invalid_profile_names_the_configuration_file_and_profile() {
        let file = "[transcode_profiles.pocket.target]\ncodec='mp3'\nmode={cbr=7}";
        let error = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("config.toml") && error.contains("pocket"),
            "{error}"
        );
    }

    #[test]
    fn a_cache_budget_fits_in_53_bits() {
        assert_eq!(bytes("8388607 GiB"), Some(8_388_607 << 30));
        assert_eq!(bytes("8388608 GiB"), None);
    }

    #[test]
    fn each_setting_keeps_where_it_was_given() {
        let flags = Flags {
            name: Some("Kitchen Speakers".to_owned()),
            ..Flags::default()
        };
        let settings = resolve(
            Path::new(ROOT),
            &flags,
            &env(&[(LISTEN_VAR, "private:4747")]),
            Some("log_level = \"warn\"\nname = \"Den\"\n"),
        )
        .unwrap();
        assert_eq!(
            settings.origins,
            Origins {
                log_level: Some(Origin::File),
                listen: Some(Origin::Environment),
                backup_dir: None,
                name: Some(Origin::Flag),
                cache_budget: None,
                ..Origins::default()
            }
        );
    }

    #[test]
    fn lookups_keep_where_each_was_given() {
        let origins = |no_lookups, vars: &[(&str, &str)], file| {
            let flags = Flags {
                no_lookups,
                ..Flags::default()
            };
            let settings = resolve(Path::new(ROOT), &flags, &env(vars), Some(file));
            let settings = settings.unwrap();
            (settings.lookups.enabled, settings.origins)
        };
        let set = "[lookups]\nenabled = true\nmusicbrainz = true\ndiscogs = false\n";
        let off = [(NO_LOOKUPS_VAR, "1")];
        for (no_lookups, vars, file, enabled, origin) in [
            (false, &[][..], "", true, None),
            (false, &[][..], set, true, Some(Origin::File)),
            (false, &off[..], set, false, Some(Origin::Environment)),
            (true, &off[..], set, false, Some(Origin::Flag)),
            // It turns nothing off, and so gives nothing.
            (false, &[(NO_LOOKUPS_VAR, "0")][..], "", true, None),
        ] {
            let (is_enabled, origins) = origins(no_lookups, vars, file);
            assert_eq!((is_enabled, origins.lookups_enabled), (enabled, origin));
            let in_file = (!file.is_empty()).then_some(Origin::File);
            assert_eq!(origins.lookups_musicbrainz, in_file);
            assert_eq!(origins.lookups_discogs, in_file);
        }
    }

    #[cfg(feature = "musicbrainz")]
    #[test]
    fn musicbrainz_address_keeps_that_the_file_gave_it() {
        for (file, origin) in [
            ("[musicbrainz]\npace_ms = 2000\n", None),
            (
                "[musicbrainz]\nurl = \"https://mirror.example/ws/2\"\n",
                Some(Origin::File),
            ),
        ] {
            let settings = resolve(Path::new(ROOT), &Flags::default(), &env(&[]), Some(file));
            assert_eq!(settings.unwrap().origins.musicbrainz_url, origin);
        }
    }

    fn resolved_volume_curve(
        flag: Option<&str>,
        variable: Option<&str>,
        file: Option<&str>,
    ) -> Result<VolumeCurve, String> {
        let variables: Vec<_> = variable
            .map(|value| (VOLUME_CURVE_VAR, value))
            .into_iter()
            .collect();
        let flags = Flags {
            volume_curve: flag.map(str::to_owned),
            ..Flags::default()
        };
        resolve(Path::new(ROOT), &flags, &env(&variables), file)
            .map(|settings| settings.volume_curve)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn the_volume_curve_defaults_to_cubic_and_follows_the_same_order() {
        const FILE: &str = "volume_curve = \"log\"\n";
        assert_eq!(
            resolved_volume_curve(None, None, None),
            Ok(VolumeCurve::Cubic)
        );
        assert_eq!(
            resolved_volume_curve(None, None, Some(FILE)),
            Ok(VolumeCurve::Log)
        );
        assert_eq!(
            resolved_volume_curve(None, Some("cubic"), Some(FILE)),
            Ok(VolumeCurve::Cubic)
        );
        assert_eq!(
            resolved_volume_curve(Some("LOG"), Some("cubic"), Some(FILE)),
            Ok(VolumeCurve::Log)
        );
        assert_eq!(
            resolved_volume_curve(None, Some(""), Some(FILE)),
            Ok(VolumeCurve::Log)
        );
    }

    #[test]
    fn a_volume_curve_other_than_cubic_or_log_is_refused() {
        assert_eq!(
            resolved_volume_curve(Some("linear"), None, None),
            Err("--volume-curve must be cubic or log".to_owned())
        );
        assert_eq!(
            resolved_volume_curve(None, Some("linear"), None),
            Err("RITORNEL_VOLUME_CURVE must be cubic or log".to_owned())
        );
        assert_eq!(
            resolved_volume_curve(None, None, Some("volume_curve = \"linear\"\n")),
            Err("volume_curve in config.toml must be cubic or log".to_owned())
        );
        assert!(
            resolved_volume_curve(None, None, Some("volume_curve = 3\n"))
                .unwrap_err()
                .starts_with("config.toml:")
        );
    }

    #[test]
    fn isolation_switches_follow_their_flag_then_their_variable() {
        let resolved = |flags: &Flags, variables: &[(&str, &str)]| {
            resolve(Path::new("/srv/ritornel"), flags, &env(variables), None)
                .map(|settings| {
                    (
                        settings.no_volumes,
                        settings.no_media_session,
                        settings.no_watch,
                        !settings.lookups.enabled,
                    )
                })
                .map_err(|error| error.to_string())
        };
        let none = Flags::default();
        assert_eq!(resolved(&none, &[]), Ok((false, false, false, false)));
        for (value, on) in [
            ("1", true),
            ("TRUE", true),
            ("0", false),
            ("false", false),
            ("", false),
        ] {
            assert_eq!(
                resolved(
                    &none,
                    &[
                        (NO_VOLUMES_VAR, value),
                        (NO_MEDIA_SESSION_VAR, value),
                        (NO_WATCH_VAR, value),
                        (NO_LOOKUPS_VAR, value)
                    ]
                ),
                Ok((on, on, on, on)),
                "{value:?}"
            );
        }
        let flags = Flags {
            no_volumes: true,
            no_media_session: true,
            no_watch: true,
            no_lookups: true,
            ..Flags::default()
        };
        assert_eq!(resolved(&flags, &[]), Ok((true, true, true, true)));
        // A flag wins, so a variable it overrides is not read.
        assert_eq!(
            resolved(&flags, &[(NO_VOLUMES_VAR, "yes")]),
            Ok((true, true, true, true))
        );
        assert_eq!(
            resolved(&none, &[(NO_VOLUMES_VAR, "yes")]),
            Err("RITORNEL_NO_VOLUMES must be 1, true, 0 or false".to_owned())
        );
        assert_eq!(
            resolved(&none, &[(NO_MEDIA_SESSION_VAR, "on")]),
            Err("RITORNEL_NO_MEDIA_SESSION must be 1, true, 0 or false".to_owned())
        );
        // None is a key of config.toml.
        assert!(
            resolve(
                Path::new("/srv/ritornel"),
                &none,
                &env(&[]),
                Some("no_volumes = true\n")
            )
            .is_err()
        );
    }

    #[test]
    fn manual_players_accept_one_lan_location_per_entry() {
        let read = |entry: &str| {
            resolve(
                Path::new("."),
                &Flags::default(),
                &|_| None,
                Some(&format!("[[external_players]]\n{entry}")),
            )
        };
        assert_eq!(
            read("host='speaker.local'").unwrap().external_players[0].as_str(),
            "http://speaker.local:49152/description.xml"
        );
        assert_eq!(
            read("host='192.168.2.3'\nport=1234")
                .unwrap()
                .external_players[0]
                .port(),
            Some(1234)
        );
        assert_eq!(
            read("url='http://127.0.0.1/dev.xml'")
                .unwrap()
                .external_players[0]
                .path(),
            "/dev.xml"
        );
        for entry in [
            "",
            "url='https://speaker.local/'",
            "port=1234",
            "host='localhost'\nport=0",
            "url='http://localhost/'\nhost='localhost'",
            "url='http://127.0.0.1/'\nport=1234",
            "url='http://8.8.8.8/'",
            "host='bad/path'",
            "url='http://name:secret@localhost/'",
            "host='localhost'\nports=2",
        ] {
            assert!(read(entry).is_err(), "{entry}");
        }
    }

    #[cfg(not(feature = "transcode"))]
    #[test]
    fn allows_backup_copy_accepts_nan_and_rejects_credential_strings() {
        assert_eq!(
            allows_backup_copy(Path::new("."), "# keep\n[transcode_profiles]\nx = nan\n"),
            Some(true)
        );
        assert_eq!(
            allows_backup_copy(
                Path::new("."),
                "[transcode_profiles]\nenv = [\"SCROBL_API_SECRET=invented\"]\n"
            ),
            None
        );
        assert_eq!(
            allows_backup_copy(Path::new("."), "\"\\u0053CROBL_API_KEY\" = \"x\"\n"),
            None
        );
        assert_eq!(
            allows_backup_copy(
                Path::new("."),
                "log_level = \"info\"\n# \"\\u0053CROBL_API_SECRET\" = \"invented-value\"\n"
            ),
            None
        );
    }

    #[test]
    fn allows_backup_copy_handles_comment_escapes_and_case_insensitive_markers() {
        let root = Path::new(".");
        assert_eq!(
            allows_backup_copy(
                root,
                "log_level = \"info\"\n# \"\\x53CROBL_API_SECRET\" = \"invented\"\n"
            ),
            None
        );
        assert_eq!(
            allows_backup_copy(root, "name = \"scrobl_api_secret=invented\"\n"),
            None
        );
        assert_eq!(
            allows_backup_copy(root, "name = \"\\u0073crobl_api_secret=invented\"\n"),
            None
        );
        assert_eq!(
            allows_backup_copy(
                root,
                "log_level = \"info\"\n# backup_dir = 'C:\\Users\\me\\Backups'\n"
            ),
            Some(true)
        );
        assert_eq!(
            allows_backup_copy(root, "name = \"Disc #1 \\u00e9\"\n"),
            Some(true)
        );
        assert_eq!(
            allows_backup_copy(root, "name = \"\"\"Disc #1 \\u00e9\"\"\"\n"),
            Some(true)
        );
        assert_eq!(
            allows_backup_copy(root, "log_level = \"info\"\n# session_key = \"x\"\n"),
            None
        );
        assert_eq!(
            allows_backup_copy(root, "name = \"\\u0061pi_key=x\"\n"),
            None
        );
    }
}
