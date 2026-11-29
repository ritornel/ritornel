//! A network speaker: a UPnP MediaRenderer on loopback that fetches the
//! audio it is given and keeps its own clock. A track ends only when the
//! test says so, so that no test races one.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use ritornel_contract::Id;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

/// The player ID of every speaker here, from its UDN.
pub(super) const PLAYER: Id =
    Id::from_bytes(0xbb7a47b5_e9ec_5eb2_bf72_e53aebe2c2df_u128.to_be_bytes());

pub(super) const NAME: &str = "Studio & Hall";

/// How long every track given to it is: long enough to be scrobbled.
pub(super) const TRACK_MS: u64 = 32_000;

const DESCRIPTION: &str = r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device><deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<manufacturer>LinkPlay</manufacturer><modelName>Tabletop</modelName><friendlyName>Studio &amp; Hall</friendlyName><UDN>uuid:TEST-123</UDN><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/av</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/render</controlURL></service>
</serviceList></device></root>"#;

/// One fetch of audio, and what the hub answered.
#[derive(Clone, Debug)]
pub(super) struct Fetched {
    pub(super) path: String,
    pub(super) status: u16,
    pub(super) head: String,
    pub(super) bytes: usize,
}

#[derive(Default)]
struct Device {
    uri: String,
    next: String,
    state: &'static str,
    medium: &'static str,
    /// Where the track was at `since`, from when it has played on.
    at_ms: u64,
    since: Option<Instant>,
    calls: Vec<(String, BTreeMap<String, String>)>,
    fetched: Vec<Fetched>,
}

impl Device {
    fn position_ms(&self) -> u64 {
        let played = self.since.map_or(0, |since| {
            u64::try_from(since.elapsed().as_millis()).unwrap()
        });
        (self.at_ms + played).min(TRACK_MS)
    }

    fn stop(&mut self, state: &'static str) {
        self.at_ms = self.position_ms();
        self.since = None;
        self.state = state;
    }

    fn play_from(&mut self, ms: u64) {
        self.at_ms = ms;
        self.since = Some(Instant::now());
        self.state = "PLAYING";
    }
}

type Shared = Arc<Mutex<Device>>;

pub(super) struct Speaker {
    pub(super) url: Url,
    device: Shared,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Speaker {
    pub(super) async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let device = Arc::new(Mutex::new(Device {
            state: "STOPPED",
            medium: "THIRD-DLNA",
            ..Device::default()
        }));
        let router = Router::new()
            .route("/description.xml", get(|| async { DESCRIPTION }))
            .route("/av", post(soap))
            .route("/render", post(soap))
            .with_state(Arc::clone(&device));
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url: Url::parse(&format!("http://{address}/description.xml")).unwrap(),
            device,
            task,
        }
    }

    /// The calls of `action` so far, by their arguments, oldest first.
    pub(super) fn calls(&self, action: &str) -> Vec<BTreeMap<String, String>> {
        let device = self.device.lock().unwrap();
        let of = device.calls.iter().filter(|(name, _)| name == action);
        of.map(|(_, args)| args.clone()).collect()
    }

    pub(super) fn forget_calls(&self) {
        self.device.lock().unwrap().calls.clear();
    }

    pub(super) fn fetched(&self) -> Vec<Fetched> {
        self.device.lock().unwrap().fetched.clone()
    }

    /// What it was told to play next, while it was.
    pub(super) fn next(&self) -> Option<String> {
        let device = self.device.lock().unwrap();
        (!device.next.is_empty()).then(|| device.next.clone())
    }

    pub(super) fn is_playing(&self) -> bool {
        self.device.lock().unwrap().state == "PLAYING"
    }

    /// The track runs out and into the next.
    pub(super) fn run_on(&self) {
        let mut device = self.device.lock().unwrap();
        device.uri = std::mem::take(&mut device.next);
        device.play_from(0);
    }

    /// Someone plays to it over AirPlay.
    pub(super) fn taken_over(&self) {
        let mut device = self.device.lock().unwrap();
        device.uri.clear();
        device.medium = "AIRPLAY";
        device.play_from(0);
    }
}

/// Fetches the audio at `uri` as a renderer does, and says what came.
async fn fetch(uri: &str) -> Fetched {
    let url = Url::parse(uri).unwrap();
    let address = SocketAddr::new(
        url.host_str().unwrap().parse().unwrap(),
        url.port().unwrap(),
    );
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {address}\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n",
        url.path()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    // Cut off if the hub lets the stream go.
    let _ = stream.read_to_end(&mut answer).await;
    let head_ends = answer.windows(4).position(|four| four == b"\r\n\r\n");
    let head = String::from_utf8_lossy(&answer[..head_ends.unwrap_or(0)]).to_lowercase();
    Fetched {
        path: url.path().to_owned(),
        status: head.split(' ').nth(1).map_or(0, |s| s.parse().unwrap()),
        bytes: answer.len() - head_ends.map_or(0, |at| at + 4),
        head,
    }
}

async fn play(device: Shared) {
    let uri = device.lock().unwrap().uri.clone();
    let fetched = fetch(&uri).await;
    let mut device = device.lock().unwrap();
    let plays = fetched.status == 206 && device.uri == uri && device.state == "TRANSITIONING";
    device.fetched.push(fetched);
    if plays {
        let at = device.at_ms;
        device.play_from(at);
    }
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn ms(clock: &str) -> u64 {
    let parts: Vec<f64> = clock.split(':').map(|part| part.parse().unwrap()).collect();
    (parts.iter().fold(0.0, |sum, part| sum * 60.0 + part) * 1000.0) as u64
}

async fn soap(State(shared): State<Shared>, headers: HeaderMap, body: String) -> String {
    let doc = roxmltree::Document::parse(&body).unwrap();
    let action = doc
        .descendants()
        .find(|node| node.has_tag_name("Body"))
        .unwrap()
        .first_element_child()
        .unwrap();
    let (name, service) = (
        action.tag_name().name(),
        action.tag_name().namespace().unwrap(),
    );
    assert_eq!(headers["soapaction"], format!("\"{service}#{name}\""));
    let args: BTreeMap<String, String> = action
        .children()
        .filter(roxmltree::Node::is_element)
        .map(|node| {
            let value = node.text().unwrap_or_default().to_owned();
            (node.tag_name().name().to_owned(), value)
        })
        .collect();
    let mut device = shared.lock().unwrap();
    device.calls.push((name.to_owned(), args.clone()));
    let mut fields = String::new();
    match name {
        "SetAVTransportURI" => {
            device.uri = args["CurrentURI"].clone();
            device.next.clear();
            device.medium = "THIRD-DLNA";
            device.at_ms = 0;
            device.since = None;
            device.state = "STOPPED";
        }
        "SetNextAVTransportURI" => device.next = args["NextURI"].clone(),
        "Play" if device.state == "PAUSED_PLAYBACK" => {
            let at = device.at_ms;
            device.play_from(at);
        }
        "Play" if !device.uri.is_empty() => {
            device.state = "TRANSITIONING";
            tokio::spawn(play(Arc::clone(&shared)));
        }
        "Pause" => device.stop("PAUSED_PLAYBACK"),
        "Stop" => device.stop("STOPPED"),
        "Seek" => {
            device.at_ms = ms(&args["Target"]);
            device.since = device.since.map(|_| Instant::now());
        }
        "GetInfoEx" => {
            for (key, value) in [
                ("CurrentTransportState", device.state.to_owned()),
                ("TrackURI", device.uri.clone()),
                ("RelTime", clock(device.position_ms())),
                ("TrackDuration", clock(TRACK_MS)),
                ("PlayMedium", device.medium.to_owned()),
                ("CurrentVolume", "30".to_owned()),
                ("CurrentMute", "0".to_owned()),
            ] {
                fields += &format!("<{key}>{value}</{key}>");
            }
        }
        "GetControlDeviceInfo" => {
            fields = r#"<Status>{"volume_control":"1"}</Status>"#.to_owned();
        }
        _ => {}
    }
    format!(
        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{name}Response xmlns:u="{service}">{fields}</u:{name}Response></s:Body></s:Envelope>"#
    )
}
