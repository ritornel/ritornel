//! A loopback MediaRenderer. Tests supply the transport samples and drive the actor one poll at a time.

use super::discovery::Device;
use super::upnp::{Description, fetch_description};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use roxmltree::Document;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use url::Url;

const DESCRIPTION: &str = r#"<root xmlns="urn:schemas-upnp-org:device-1-0"><device><deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<manufacturer>maker</manufacturer><modelName>Tabletop</modelName><modelDescription>A LiNkPlAy module</modelDescription><friendlyName>Studio &amp; Hall</friendlyName><UDN>uuid:TEST-123</UDN><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>av</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/render</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/connect</controlURL></service>
</serviceList></device></root>"#;

const STATUS: &str = r#"<Status>{"firmware":"1.2.3","project":"p","DeviceName":"Hall","volume_control":"1","max_volume":100,"upnp_uuid":"TEST-123"}</Status>"#;

const FAULT_701: &str = concat!(
    r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault>"#,
    r#"<faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>"#,
    r#"<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>701</errorCode>"#,
    r#"<errorDescription>Transition not available</errorDescription></UPnPError>"#,
    r#"</detail></s:Fault></s:Body></s:Envelope>"#,
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StartupPauseMode {
    #[default]
    Accept,
    RefuseUntilPlaying,
    IgnoreWithoutReplyUntilPlaying,
}

#[derive(Default)]
pub(crate) struct Firmware {
    pub(crate) info: BTreeMap<String, String>,
    pub(crate) calls: Vec<(String, BTreeMap<String, String>)>,
    pub(crate) next: String,
    pub(crate) standard: bool,
    pub(crate) faults: std::collections::HashSet<String>,
    pub(crate) startup_pause: StartupPauseMode,
    pub(crate) bad_info: bool,
    pub(crate) bad_info_remaining: usize,
    pub(crate) ignore_info: bool,
    pub(crate) generic: bool,
    pub(crate) play_gate: Option<Arc<PlayGate>>,
    pub(crate) info_gate: Option<Arc<PlayGate>>,
}
#[derive(Default)]
pub(crate) struct PlayGate {
    pub(crate) entered: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
    pub(crate) stopped: tokio::sync::Notify,
}

impl Firmware {
    pub(crate) fn set(&mut self, key: &str, value: &str) {
        self.info.insert(key.into(), value.into());
    }
}

pub(crate) struct Mock {
    pub(crate) url: Url,
    pub(crate) firmware: Arc<Mutex<Firmware>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Mock {
    pub(crate) async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/upnp/description.xml",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let firmware = Arc::new(Mutex::new(Firmware::default()));
        {
            let mut f = firmware.lock().unwrap();
            for (k, v) in [
                ("RelTime", "00:01:00"),
                ("TrackDuration", "00:01:00"),
                ("CurrentTransportState", "STOPPED"),
                ("PlayMedium", "THIRD-DLNA"),
                ("CurrentVolume", "30"),
                ("CurrentMute", "0"),
            ] {
                f.set(k, v);
            }
        }
        let router = Router::new()
            .route(
                "/upnp/description.xml",
                get(|State(f): State<Arc<Mutex<Firmware>>>| async move {
                    if f.lock().unwrap().generic {
                        DESCRIPTION.replace("LiNkPlAy", "generic")
                    } else {
                        DESCRIPTION.to_owned()
                    }
                }),
            )
            .route("/upnp/av", post(soap))
            .route("/render", post(soap))
            .with_state(firmware.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            url,
            firmware,
            task,
        }
    }
    pub(crate) async fn description(&self) -> Description {
        fetch_description(self.url.clone()).await.unwrap()
    }
    pub(crate) async fn device(&self) -> Device {
        let description = self.description().await;
        Device {
            player_id: super::upnp::external_player_id(&description.udn),
            control: super::upnp::Upnp::new(description),
            fixed_volume: false,
            external_source: None,
            volume: None,
            muted: None,
            reachable: true,
            since_ms: 0,
        }
    }
    pub(crate) fn set(&self, key: &str, value: &str) {
        self.firmware.lock().unwrap().set(key, value);
    }
}
async fn soap(
    State(f): State<Arc<Mutex<Firmware>>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    let (play_gate, info_gate) = {
        let f = f.lock().unwrap();
        (f.play_gate.clone(), f.info_gate.clone())
    };
    let soap_action = headers["soapaction"].to_str().unwrap();
    if let Some(gate) = &play_gate
        && soap_action.ends_with("#Play\"")
    {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    if let Some(gate) = &info_gate
        && soap_action.ends_with("#GetInfoEx\"")
    {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    let doc = Document::parse(&body).unwrap();
    let action = doc
        .descendants()
        .find(|n| n.has_tag_name("Body"))
        .unwrap()
        .first_element_child()
        .unwrap();
    let name = action.tag_name().name();
    let service = action.tag_name().namespace().unwrap();
    assert_eq!(headers["soapaction"], format!("\"{service}#{name}\""));
    let args: BTreeMap<_, _> = action
        .children()
        .filter(|n| n.is_element())
        .map(|n| {
            (
                n.tag_name().name().to_owned(),
                n.text().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert_eq!(args["InstanceID"], "0");
    if name == "Pause" {
        let ignore = {
            let mut f = f.lock().unwrap();
            let playing = f
                .info
                .get("CurrentTransportState")
                .is_some_and(|s| s == "PLAYING");
            if !playing
                && !f.faults.contains(name)
                && f.startup_pause == StartupPauseMode::IgnoreWithoutReplyUntilPlaying
            {
                f.calls.push((name.into(), args.clone()));
                true
            } else {
                false
            }
        };
        if ignore {
            return std::future::pending().await;
        }
    }
    if name == "GetInfoEx" {
        let ignore = {
            let mut f = f.lock().unwrap();
            if f.ignore_info {
                f.calls.push((name.into(), args.clone()));
                true
            } else {
                false
            }
        };
        if ignore {
            return std::future::pending().await;
        }
    }
    let mut f = f.lock().unwrap();
    f.calls.push((name.into(), args.clone()));
    if f.faults.contains(name) {
        return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
    }
    if name == "Pause" && f.startup_pause != StartupPauseMode::Accept {
        let playing = f
            .info
            .get("CurrentTransportState")
            .is_some_and(|s| s == "PLAYING");
        if !playing {
            return (StatusCode::INTERNAL_SERVER_ERROR, FAULT_701.to_owned());
        }
        f.set("CurrentTransportState", "PAUSED_PLAYBACK");
    }
    if name == "GetInfoEx" && (f.bad_info || f.bad_info_remaining > 0) {
        if f.bad_info_remaining > 0 {
            f.bad_info_remaining -= 1;
        }
        return (StatusCode::OK, "invalid XML".into());
    }
    let mut fields = String::new();
    match name {
        "SetAVTransportURI" => f.set("TrackURI", &args["CurrentURI"]),
        "SetNextAVTransportURI" => f.next = args["NextURI"].clone(),
        "GetInfoEx" if f.standard => return (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
        "GetInfoEx" | "GetPositionInfo" | "GetTransportInfo" | "GetMediaInfo" | "GetVolume"
        | "GetMute" => {
            for (k, v) in &f.info {
                let include = match name {
                    "GetInfoEx" => true,
                    "GetPositionInfo" => matches!(
                        k.as_str(),
                        "RelTime" | "TrackDuration" | "TrackURI" | "TrackMetaData"
                    ),
                    "GetTransportInfo" => k == "CurrentTransportState",
                    "GetMediaInfo" => k == "CurrentURI",
                    "GetVolume" => k == "CurrentVolume",
                    _ => k == "CurrentMute",
                };
                if include {
                    fields += &format!(
                        "<{k}>{}</{k}>",
                        v.replace('&', "&amp;")
                            .replace('<', "&lt;")
                            .replace('>', "&gt;")
                    );
                }
            }
        }
        "GetControlDeviceInfo" => fields = STATUS.to_owned(),
        "Seek" => assert_eq!(args["Unit"], "REL_TIME"),
        "Play" => assert_eq!(args["Speed"], "1"),
        "SetVolume" | "SetMute" => assert_eq!(args["Channel"], "Master"),
        "Stop" => {
            if let Some(gate) = play_gate {
                gate.stopped.notify_one();
            }
        }
        "Pause" => (),
        _ => panic!("unexpected action {name}"),
    }
    (
        StatusCode::OK,
        format!(
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{name}Response xmlns:u="{service}">{fields}</u:{name}Response></s:Body></s:Envelope>"#
        ),
    )
}
