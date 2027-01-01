//! HTTP control of a single MediaRenderer. SOAP bodies and media URLs never enter diagnostics.

use std::{collections::BTreeMap, fmt, net::IpAddr, time::Duration};

use axum::{body::Body, http::Request};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use ritornel_contract::Id;
use ritornel_playback::TrackMeta;
use roxmltree::{Document, Node};
use sha1::{Digest, Sha1};
use url::Url;

type Http = Client<HttpConnector, Body>;

const AV: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const CM: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
pub(crate) const FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Unreachable,
    Fault,
    Invalid,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreachable => "the renderer did not answer",
            Self::Fault => "the renderer refused the UPnP action",
            Self::Invalid => "invalid renderer address or response",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Description {
    pub friendly_name: String,
    pub manufacturer: String,
    pub model_name: String,
    pub model_description: String,
    pub udn: String,
    pub description_url: Url,
    pub renderer_ip: IpAddr,
    pub av_transport_url: Url,
    pub rendering_control_url: Url,
    pub connection_manager_url: Option<Url>,
}

impl Description {
    pub(crate) fn is_wiim_or_linkplay(&self) -> bool {
        [
            &self.manufacturer,
            &self.model_name,
            &self.model_description,
        ]
        .iter()
        .any(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("wiim") || s.contains("linkplay")
        })
    }
}

pub(crate) fn external_player_id(udn: &str) -> Id {
    // A stable namespace shared by all hubs, independent of the device's address or name.
    const NAMESPACE: [u8; 16] = 0x94bfb380_6ed7_4973_8398_683371db63e5u128.to_be_bytes();
    let udn = udn.trim().to_ascii_lowercase();
    let digest = Sha1::new()
        .chain_update(NAMESPACE)
        .chain_update(udn.strip_prefix("uuid:").unwrap_or(&udn))
        .finalize();
    let mut bytes = [0u8; 16];
    for (out, hash) in bytes.iter_mut().zip(digest) {
        *out = hash;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Id::from_bytes(bytes)
}

fn child<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.has_tag_name(name))?
        .text()
        .map(str::trim)
}

fn description(xml: &str, location: Url, ip: IpAddr) -> Result<Description, Error> {
    let doc = Document::parse(xml).map_err(|_| Error::Invalid)?;
    let root = doc.root_element();
    let base = child(root, "URLBase")
        .map(|u| location.join(u))
        .transpose()
        .map_err(|_| Error::Invalid)?
        .unwrap_or_else(|| location.clone());
    let device = root
        .descendants()
        .find(|n| {
            child(*n, "deviceType")
                .is_some_and(|t| t.starts_with("urn:schemas-upnp-org:device:MediaRenderer:"))
        })
        .ok_or(Error::Invalid)?;
    let service = |kind| -> Result<Option<Url>, Error> {
        let path = device
            .children()
            .find(|n| n.has_tag_name("serviceList"))
            .into_iter()
            .flat_map(|n| n.children())
            .find(|n| child(*n, "serviceType") == Some(kind))
            .and_then(|n| child(n, "controlURL"));
        path.map(|p| {
            let mut url = base.join(p).map_err(|_| Error::Invalid)?;
            if url.scheme() != "http"
                || (url.host() != location.host()
                    && url
                        .host_str()
                        .and_then(|h| h.trim_matches(['[', ']']).parse::<IpAddr>().ok())
                        != Some(ip))
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(Error::Invalid);
            }
            url.set_ip_host(ip).map_err(|_| Error::Invalid)?;
            Ok(url)
        })
        .transpose()
    };
    let udn = child(device, "UDN")
        .filter(|u| !u.is_empty() && !u.eq_ignore_ascii_case("uuid:"))
        .ok_or(Error::Invalid)?;
    Ok(Description {
        friendly_name: child(device, "friendlyName").unwrap_or(udn).into(),
        manufacturer: child(device, "manufacturer").unwrap_or_default().into(),
        model_name: child(device, "modelName").unwrap_or_default().into(),
        model_description: child(device, "modelDescription").unwrap_or_default().into(),
        udn: udn.into(),
        av_transport_url: service(AV)?.ok_or(Error::Invalid)?,
        rendering_control_url: service(RC)?.ok_or(Error::Invalid)?,
        connection_manager_url: service(CM)?,
        description_url: location,
        renderer_ip: ip,
    })
}

/// Disable HTTP/1.1 connection pooling: LinkPlay/WiiM UPnP servers reply with
/// `Connection: keep-alive` and close the TCP socket immediately after the
/// response body, so reusing a pooled socket fails back-to-back SOAP POSTs.
/// Outgoing requests also send `Connection: close` so compliant renderers do
/// not hold sockets idle until their own timeout.
fn client() -> Http {
    Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build_http()
}

pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
const LOAD_TIMEOUT: Duration = Duration::from_secs(8);
// Zero is unprobed. Once GetInfoEx succeeds, a later fault can only trigger
// a single standard poll, including when two requests overlap.
const DIALECT_STANDARD_ONLY: u8 = 1;
const DIALECT_EXTENDED: u8 = 2;

async fn read(
    http: &Http,
    request: Request<Body>,
    timeout: Duration,
    action: &str,
) -> Result<String, Error> {
    match tokio::time::timeout(timeout, async {
        let response = http.request(request).await.map_err(|error| {
            let cause = std::error::Error::source(&error).map(tracing::field::display);
            tracing::debug!(action, %error, cause, "renderer HTTP request failed");
            Error::Unreachable
        })?;
        let status = response.status();
        if !status.is_success() {
            tracing::debug!(
                action,
                status = status.as_u16(),
                "renderer HTTP status was not successful"
            );
            return Err(Error::Fault);
        }
        let bytes = axum::body::to_bytes(Body::new(response.into_body()), 512 * 1024)
            .await
            .map_err(|_| Error::Invalid)?;
        String::from_utf8(bytes.into()).map_err(|_| Error::Invalid)
    })
    .await
    {
        Ok(result) => result,
        Err(_) => {
            tracing::debug!(action, ?timeout, "renderer HTTP request timed out");
            Err(Error::Unreachable)
        }
    }
}

/// Resolve a manual host once, then use the same LAN address for control and audio admission.
pub(crate) async fn fetch_description(url: Url) -> Result<Description, Error> {
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Invalid);
    }
    let host = url.host().ok_or(Error::Invalid)?;
    let ip = match host {
        url::Host::Ipv4(ip) => ip.into(),
        url::Host::Ipv6(ip) => ip.into(),
        url::Host::Domain(name) => tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::lookup_host((name, url.port_or_known_default().ok_or(Error::Invalid)?)),
        )
        .await
        .map_err(|_| Error::Unreachable)?
        .map_err(|_| Error::Unreachable)?
        .map(|a| a.ip())
        .find(|ip| crate::Listen::private_on_port(0).admits(*ip))
        .ok_or(Error::Unreachable)?,
    };
    if !crate::Listen::private_on_port(0).admits(ip) {
        return Err(Error::Invalid);
    }
    let mut target = url.clone();
    target.set_ip_host(ip).map_err(|_| Error::Invalid)?;
    let request = Request::get(target.as_str())
        .header("host", url.authority())
        .header("connection", "close")
        .body(Body::empty())
        .map_err(|_| Error::Invalid)?;
    let xml = read(&client(), request, DEFAULT_TIMEOUT, "description").await?;
    description(&xml, url, ip)
}

fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn milliseconds(s: &str) -> Option<u64> {
    let (hours, rest) = s.split_once(':')?;
    let (minutes, seconds) = rest.split_once(':')?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok()?;
    if minutes >= 60 || seconds >= 60 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis: u64 = fraction
        .bytes()
        .take(3)
        .zip([100, 10, 1])
        .map(|(b, place)| u64::from(b - b'0') * place)
        .sum();
    hours
        .parse::<u64>()
        .ok()?
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60000 + seconds * 1000 + millis)
}

pub(crate) fn didl(meta: &TrackMeta, audio: &str, cover: Option<&str>) -> String {
    use std::fmt::Write;
    let mut xml = String::from(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="0" parentID="-1" restricted="1">"#,
    );
    for (tag, value) in [
        ("dc:title", meta.title.as_deref()),
        ("upnp:artist", meta.artist.as_deref()),
        ("upnp:album", meta.album.as_deref()),
        ("upnp:albumArtURI", cover),
        ("upnp:class", Some("object.item.audioItem.musicTrack")),
    ] {
        if let Some(value) = value {
            let _ = write!(xml, "<{tag}>{}</{tag}>", escaped(value));
        }
    }
    let mime = escaped(meta.mime.as_deref().unwrap_or("application/octet-stream"));
    let _ = write!(
        xml,
        r#"<res protocolInfo="http-get:*:{mime}:{FEATURES}" size="{}""#,
        meta.size_bytes
    );
    if let Some(ms) = meta.duration_ms {
        let _ = write!(
            xml,
            r#" duration="{}:{:02}:{:02}""#,
            ms / 3600000,
            ms / 60000 % 60,
            ms / 1000 % 60
        );
    }
    for (name, value) in [
        ("sampleFrequency", meta.sample_rate_hz),
        ("bitsPerSample", meta.bit_depth),
        ("nrAudioChannels", meta.channels),
    ] {
        if let Some(v) = value {
            let _ = write!(xml, r#" {name}="{v}""#);
        }
    }
    let _ = write!(xml, ">{}</res></item></DIDL-Lite>", escaped(audio));
    xml
}

type Fields = BTreeMap<String, String>;

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Info {
    pub state: String,
    pub duration_ms: Option<u64>,
    pub uri: String,
    pub metadata: String,
    pub position_ms: Option<u64>,
    pub volume: Option<u8>,
    pub muted: Option<bool>,
    pub medium: String,
    pub track_source: String,
    pub spotify_active: bool,
    pub slave: bool,
    pub slave_list: String,
    pub extended: bool,
}
impl fmt::Debug for Info {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Info")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

fn volume(s: &str) -> Option<u8> {
    s.trim().parse().ok().filter(|v| *v <= 100)
}
fn boolean(s: &str) -> Option<bool> {
    match s.trim() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

impl Info {
    fn from_fields(mut values: Fields) -> Self {
        let mut take = |name: &str| values.remove(name).unwrap_or_default();
        let metadata = take("TrackMetaData");
        let duration_ms = milliseconds(&take("TrackDuration"))
            .filter(|ms| *ms > 0)
            .or_else(|| {
                let doc = Document::parse(&metadata).ok()?;
                let res = doc.descendants().find(|n| n.has_tag_name("res"))?;
                milliseconds(res.attribute("duration")?)
            });
        Self {
            state: take("CurrentTransportState"),
            duration_ms,
            uri: take("TrackURI"),
            metadata,
            position_ms: milliseconds(&take("RelTime")),
            volume: volume(&take("CurrentVolume")),
            muted: boolean(&take("CurrentMute")),
            medium: take("PlayMedium"),
            track_source: take("TrackSource"),
            spotify_active: take("SpotifyActive") == "1",
            slave: take("SlaveFlag") == "1",
            slave_list: take("SlaveList"),
            extended: false,
        }
    }
    /// Positive check for gating retried startup pauses on extended renderers:
    /// requires `PlayMedium` to normalise to `THIRD-DLNA` (`Linkplay2020/wiim`,
    /// `src/wiim/consts.py`), matching [`input_name`]. Unrecognised or empty
    /// values fail closed.
    pub(crate) fn is_dlna_medium(&self) -> bool {
        normalised_tag(&self.medium) == "thirddlna"
    }
    pub(crate) fn external_source(&self) -> Option<String> {
        if let Some(name) = input_name(&self.medium).or_else(|| input_name(&self.track_source)) {
            return Some(name.to_owned());
        }
        // LinkPlay keeps SpotifyActive=1 after a DLNA source takes back
        // control (PlayMedium becomes THIRD-DLNA while Spotify Connect stays
        // attached). Only fall back to it when PlayMedium is absent or the
        // active URI is still Spotify's.
        if self.spotify_active
            && (self.medium.trim().is_empty() || self.uri.trim_start().starts_with("spotify:"))
        {
            return Some("Spotify".into());
        }
        None
    }
}

/// A URI or metadata returned by the device must never become a diagnostic.
pub(super) fn source_label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 40
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')))
    .then_some(value)
}
fn normalised_tag(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '_', '-'], "")
}
fn input_name(value: &str) -> Option<&'static str> {
    match normalised_tag(value).as_str() {
        "airplay" | "airplay2" => Some("AirPlay"),
        "bluetooth" | "bt" => Some("Bluetooth"),
        "linein" | "aux" | "lineinput" => Some("Line In"),
        "optical" | "spdif" => Some("Optical"),
        "coax" | "coaxial" => Some("Coax"),
        "hdmi" | "hdmiarc" => Some("HDMI"),
        "spotify" => Some("Spotify"),
        "radio" | "internetradio" => Some("Radio"),
        "tunein" => Some("TuneIn"),
        "tidal" | "tidalconnect" => Some("Tidal"),
        "qobuz" | "qobuzconnect" => Some("Qobuz"),
        "amazon" | "amazonmusic" => Some("Amazon Music"),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeviceInfo {
    pub firmware: Option<String>,
    pub project: Option<String>,
    pub device_name: Option<String>,
    pub volume_control: Option<String>,
    pub max_volume: Option<String>,
    pub upnp_uuid: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Upnp {
    pub device: Description,
    http: Http,
    dialect: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

// A registry update is observable when the endpoint changes. The HTTP client
// and the learned SOAP dialect are shared implementation details.
impl PartialEq for Upnp {
    fn eq(&self, other: &Self) -> bool {
        self.device == other.device
    }
}
impl Eq for Upnp {}

impl Upnp {
    pub(crate) fn new(device: Description) -> Self {
        Self {
            device,
            http: client(),
            dialect: Default::default(),
        }
    }

    pub(super) fn at(&self, device: Description) -> Self {
        Self {
            device,
            ..self.clone()
        }
    }

    async fn action(
        &self,
        service: &str,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<Fields, Error> {
        self.action_with_timeout(service, action, args, DEFAULT_TIMEOUT)
            .await
    }

    async fn action_with_timeout(
        &self,
        service: &str,
        action: &str,
        args: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Fields, Error> {
        use std::fmt::Write;
        let url = if service == AV {
            &self.device.av_transport_url
        } else {
            &self.device.rendering_control_url
        };
        let mut body = format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{service}"><InstanceID>0</InstanceID>"#
        );
        for (name, value) in args {
            let _ = write!(body, "<{name}>{}</{name}>", escaped(value));
        }
        let _ = write!(body, "</u:{action}></s:Body></s:Envelope>");
        let xml = read(
            &self.http,
            Request::post(url.as_str())
                .header("Content-Type", "text/xml; charset=\"utf-8\"")
                .header("SOAPAction", format!("\"{service}#{action}\""))
                .header("Connection", "close")
                .body(Body::from(body))
                .map_err(|_| Error::Invalid)?,
            timeout,
            action,
        )
        .await?;
        let doc = Document::parse(&xml).map_err(|_| Error::Invalid)?;
        let soap = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("Body"))
            .ok_or(Error::Invalid)?;
        if soap.children().any(|n| n.has_tag_name("Fault")) {
            return Err(Error::Fault);
        }
        let name = format!("{action}Response");
        let response = soap
            .children()
            .find(|n| n.has_tag_name(name.as_str()))
            .ok_or(Error::Invalid)?;
        Ok(response
            .children()
            .filter(Node::is_element)
            .map(|n| {
                (
                    n.tag_name().name().into(),
                    n.text().unwrap_or("").trim().into(),
                )
            })
            .collect())
    }
    pub(crate) async fn set_uri(&self, next: bool, uri: &str, metadata: &str) -> Result<(), Error> {
        let (action, url, meta) = if next {
            ("SetNextAVTransportURI", "NextURI", "NextURIMetaData")
        } else {
            ("SetAVTransportURI", "CurrentURI", "CurrentURIMetaData")
        };
        // Switching away from an active external source such as AirPlay can
        // take several seconds before SetAVTransportURI answers.
        let timeout = if next { DEFAULT_TIMEOUT } else { LOAD_TIMEOUT };
        self.action_with_timeout(AV, action, &[(url, uri), (meta, metadata)], timeout)
            .await
            .map(drop)
    }
    pub(crate) async fn play(&self) -> Result<(), Error> {
        self.action(AV, "Play", &[("Speed", "1")]).await.map(drop)
    }
    pub(crate) async fn pause(&self, timeout: Duration) -> Result<(), Error> {
        self.action_with_timeout(AV, "Pause", &[], timeout)
            .await
            .map(drop)
    }
    pub(crate) fn uses_extended(&self) -> bool {
        self.dialect.load(std::sync::atomic::Ordering::Relaxed) == DIALECT_EXTENDED
    }
    pub(crate) async fn stop(&self) -> Result<(), Error> {
        self.action(AV, "Stop", &[]).await.map(drop)
    }
    pub(crate) async fn seek(&self, ms: u64) -> Result<(), Error> {
        self.action(AV, "Seek", &[("Unit", "REL_TIME"), ("Target", &time(ms))])
            .await
            .map(drop)
    }
    pub(crate) async fn info(&self) -> Result<Info, Error> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.dialect.load(Relaxed) != DIALECT_STANDARD_ONLY {
            match self.action(AV, "GetInfoEx", &[]).await {
                Ok(fields) => {
                    self.dialect.store(DIALECT_EXTENDED, Relaxed);
                    let mut info = Info::from_fields(fields);
                    info.extended = true;
                    return Ok(info);
                }
                Err(Error::Fault) => {
                    self.dialect.fetch_max(DIALECT_STANDARD_ONLY, Relaxed);
                }
                Err(e) => return Err(e),
            }
        }
        // Read volume and mute before transport and position so ownership
        // evidence is the last thing read before a follow-up Pause. Both
        // remain optional so a failed or timed-out volume read cannot block
        // transport or takeover reads.
        let vol = self.volume().await.ok();
        let muted = self.muted().await.ok();
        let mut fields = self.action(AV, "GetTransportInfo", &[]).await?;
        fields.extend(self.action(AV, "GetPositionInfo", &[]).await?);
        let mut info = Info::from_fields(fields);
        if info.uri.is_empty() || info.uri == "NOT_IMPLEMENTED" {
            info.uri = self.media_uri().await?.unwrap_or_default();
        }
        info.volume = vol;
        info.muted = muted;
        Ok(info)
    }
    pub(crate) async fn media_uri(&self) -> Result<Option<String>, Error> {
        Ok(self
            .action(AV, "GetMediaInfo", &[])
            .await?
            .remove("CurrentURI"))
    }
    pub(crate) async fn volume(&self) -> Result<u8, Error> {
        self.action(RC, "GetVolume", &[("Channel", "Master")])
            .await?
            .get("CurrentVolume")
            .and_then(|s| volume(s))
            .ok_or(Error::Invalid)
    }
    pub(crate) async fn muted(&self) -> Result<bool, Error> {
        self.action(RC, "GetMute", &[("Channel", "Master")])
            .await?
            .get("CurrentMute")
            .and_then(|s| boolean(s))
            .ok_or(Error::Invalid)
    }
    pub(crate) async fn set_volume(&self, value: u8) -> Result<(), Error> {
        self.action(
            RC,
            "SetVolume",
            &[
                ("Channel", "Master"),
                ("DesiredVolume", &value.min(100).to_string()),
            ],
        )
        .await
        .map(drop)
    }
    pub(crate) async fn set_mute(&self, value: bool) -> Result<(), Error> {
        self.action(
            RC,
            "SetMute",
            &[
                ("Channel", "Master"),
                ("DesiredMute", if value { "1" } else { "0" }),
            ],
        )
        .await
        .map(drop)
    }
    pub(crate) async fn device_info(&self) -> Result<DeviceInfo, Error> {
        let data = self.action(RC, "GetControlDeviceInfo", &[]).await?;
        let status: serde_json::Value =
            serde_json::from_str(data.get("Status").ok_or(Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
        let field = |name: &str| {
            status.get(name).and_then(|v| match v {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        };
        Ok(DeviceInfo {
            firmware: field("firmware"),
            project: field("project"),
            device_name: field("DeviceName"),
            volume_control: field("volume_control"),
            max_volume: field("max_volume"),
            upnp_uuid: field("upnp_uuid"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const DESCRIPTION_XML: &str = concat!(
        r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device>"#,
        r#"<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>"#,
        r#"<manufacturer>Linkplay</manufacturer><modelName>Tabletop</modelName>"#,
        r#"<modelDescription>Linkplay Renderer</modelDescription>"#,
        r#"<friendlyName>Studio</friendlyName><UDN>uuid:TEST-KEEPALIVE</UDN>"#,
        r#"<serviceList><service>"#,
        r#"<serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>"#,
        r#"<controlURL>/upnp/av</controlURL></service><service>"#,
        r#"<serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>"#,
        r#"<controlURL>/upnp/rc</controlURL></service></serviceList></device></root>"#,
    );

    async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let headers = String::from_utf8(buf[..header_end].to_vec()).ok()?;
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(headers)
    }

    fn soap_response(headers: &str) -> String {
        if headers.starts_with("GET /description.xml ") {
            return DESCRIPTION_XML.to_owned();
        }
        let action = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("soapaction")
                    .then(|| value.trim().trim_matches('"'))
            })
            .unwrap();
        let (service, name) = action.split_once('#').unwrap();
        let fields = match name {
            "GetInfoEx" => {
                "<CurrentTransportState>PLAYING</CurrentTransportState>\
                 <TrackURI>http://127.0.0.1:4747/v1/stream/a/track.flac</TrackURI>\
                 <PlayMedium>THIRD-DLNA</PlayMedium>"
            }
            _ => "",
        };
        format!(
            concat!(
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>"#,
                r#"<u:{name}Response xmlns:u="{service}">{fields}</u:{name}Response>"#,
                r#"</s:Body></s:Envelope>"#,
            ),
            name = name,
            service = service,
            fields = fields,
        )
    }

    /// Mimics LinkPlay/WiiM UPnP HTTP/1.1 servers: replies `CONNECTION: keep-alive`
    /// even when the client sends `Connection: close`, and holds each socket open
    /// without serving a second request. Reusing a pooled socket hits an immediate
    /// EOF when the task drops the stream without replying, whereas closing each
    /// socket cleanly lets every server task observe EOF and exit.
    #[tokio::test]
    async fn back_to_back_soap_actions_never_reuse_false_keepalive_sockets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let close_headers = Arc::new(Mutex::new(Vec::<bool>::new()));
        let conn_tasks = Arc::new(Mutex::new(Vec::new()));
        let server_conns = Arc::clone(&connections);
        let server_headers = Arc::clone(&close_headers);
        let server_tasks = Arc::clone(&conn_tasks);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                server_conns.fetch_add(1, Ordering::SeqCst);
                let headers_log = Arc::clone(&server_headers);
                let task = tokio::spawn(async move {
                    let Some(headers) = read_request(&mut stream).await else {
                        return false;
                    };
                    let saw_close = headers.lines().any(|line| {
                        line.split_once(':').is_some_and(|(k, v)| {
                            k.eq_ignore_ascii_case("connection")
                                && v.trim().eq_ignore_ascii_case("close")
                        })
                    });
                    headers_log.lock().unwrap().push(saw_close);
                    let body = soap_response(&headers);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nCONNECTION: keep-alive\r\n\
                         CONTENT-LENGTH: {}\r\nCONTENT-TYPE: text/xml; charset=\"utf-8\"\r\n\r\n\
                         {body}",
                        body.len()
                    );
                    if stream.write_all(response.as_bytes()).await.is_err() {
                        return false;
                    }
                    let _ = stream.flush().await;
                    let mut extra = [0u8; 1];
                    matches!(stream.read(&mut extra).await, Ok(0))
                });
                server_tasks.lock().unwrap().push(task);
            }
        });

        let url = Url::parse(&format!("http://{addr}/description.xml")).unwrap();
        let desc = fetch_description(url).await.unwrap();
        let upnp = Upnp::new(desc);
        upnp.stop().await.unwrap();
        upnp.set_uri(false, "http://127.0.0.1:4747/v1/stream/a/track.flac", "")
            .await
            .unwrap();
        upnp.play().await.unwrap();
        assert_eq!(upnp.info().await.unwrap().state, "PLAYING");
        upnp.set_uri(true, "http://127.0.0.1:4747/v1/stream/b/track.flac", "")
            .await
            .unwrap();
        drop(upnp);

        server.abort();
        assert_eq!(connections.load(Ordering::SeqCst), 6);
        let saw_close = close_headers.lock().unwrap().clone();
        assert_eq!(saw_close.len(), 6);
        assert!(saw_close.iter().all(|v| *v));
        let tasks = std::mem::take(&mut *conn_tasks.lock().unwrap());
        assert_eq!(tasks.len(), 6);
        tokio::time::timeout(Duration::from_secs(5), async {
            for task in tasks {
                assert!(task.await.unwrap(), "client did not close socket cleanly");
            }
        })
        .await
        .expect("server tasks never observed client EOF");
    }
}
