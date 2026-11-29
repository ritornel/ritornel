//! Discovery sources supply description URLs. Only a successful UPnP probe identifies a player.

use super::upnp::{Description, Error, Upnp, external_player_id, fetch_description};
use crate::Listen;
use mdns_sd::{ServiceDaemon, ServiceEvent};
use ritornel_contract::Id;
use ritornel_engine::Clock;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior},
};
use url::Url;

const PROBE_INTERVAL: Duration = Duration::from_secs(10);
const GRACE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub player_id: Id,
    pub description: Description,
    pub fixed_volume: bool,
    pub external_source: Option<String>,
    pub reachable: bool,
    /// When the current reachability began, in Unix milliseconds.
    pub since_ms: i64,
}
pub type Devices = BTreeMap<Id, Device>;

/// Dropping the registry stops the browsers, probes and timers it owns.
#[derive(Debug)]
pub struct ExternalDiscovery {
    devices: watch::Receiver<Devices>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for ExternalDiscovery {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ExternalDiscovery {
    pub fn start_for_hub(listen: Listen, manual: Vec<Url>, clock: Arc<dyn Clock>) -> Option<Self> {
        if !listen.is_private() {
            return None;
        }
        let (updates, devices) = watch::channel(Devices::new());
        let task = tokio::spawn(discover(manual, clock, updates));
        Some(Self { devices, task })
    }
    pub fn subscribe(&self) -> watch::Receiver<Devices> {
        self.devices.clone()
    }
}

#[derive(Clone)]
struct Candidate {
    url: Url,
    fallback: Option<Url>,
    manual: bool,
}

enum Observation {
    Visible(Box<Device>),
    Hidden(Id),
}

async fn probe(c: &Candidate) -> Result<Observation, Error> {
    let desc = match fetch_description(c.url.clone()).await {
        Err(Error::Unreachable) if c.fallback.is_some() => {
            fetch_description(c.fallback.clone().ok_or(Error::Invalid)?).await?
        }
        result => result?,
    };
    let id = external_player_id(&desc.udn);
    if !c.manual && !desc.is_wiim_or_linkplay() {
        return Err(Error::Invalid);
    }
    let upnp = Upnp::new(desc);
    let info = upnp.info().await?;
    if info.slave {
        return Ok(Observation::Hidden(id));
    }
    let fixed_volume = upnp
        .device_info()
        .await
        .ok()
        .and_then(|i| i.volume_control)
        .is_some_and(|v| v != "0");
    Ok(Observation::Visible(Box::new(Device {
        player_id: id,
        description: upnp.device,
        fixed_volume,
        external_source: info.external_source(),
        reachable: true,
        since_ms: 0,
    })))
}

#[derive(Default)]
struct Registry {
    devices: Devices,
    offline: BTreeMap<Id, Instant>,
    origins: BTreeMap<Id, Url>,
}
impl Registry {
    fn observe(&mut self, url: &Url, result: Result<Observation, Error>, now: Instant, ms: i64) {
        match result {
            Ok(Observation::Visible(mut device)) => {
                self.offline.remove(&device.player_id);
                self.origins.insert(device.player_id, url.clone());
                device.since_ms = self
                    .devices
                    .get(&device.player_id)
                    .filter(|d| d.reachable)
                    .map_or(ms, |d| d.since_ms);
                self.devices.insert(device.player_id, *device);
            }
            Ok(Observation::Hidden(id)) => {
                self.devices.remove(&id);
                self.offline.remove(&id);
                self.origins.remove(&id);
            }
            Err(_) => {
                for d in self
                    .devices
                    .values_mut()
                    .filter(|d| d.reachable && self.origins.get(&d.player_id) == Some(url))
                {
                    d.reachable = false;
                    d.since_ms = ms;
                    self.offline.insert(d.player_id, now);
                }
            }
        }
    }
    fn expire(&mut self, now: Instant, grace: Duration) {
        self.offline.retain(|id, since| {
            if now.duration_since(*since) >= grace {
                self.devices.remove(id);
                self.origins.remove(id);
                false
            } else {
                true
            }
        });
    }
}

async fn discover(manual: Vec<Url>, clock: Arc<dyn Clock>, updates: watch::Sender<Devices>) {
    let (source, mut candidates) = mpsc::channel(128);
    let mut browsers = JoinSet::new();
    browsers.spawn(mdns(source.clone()));
    browsers.spawn(ssdp(source));
    let mut refresh = tokio::time::interval(PROBE_INTERVAL);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut registry = Registry::default();
    let mut pending = HashSet::new();
    let mut probes = JoinSet::new();
    let manual: HashSet<_> = manual.into_iter().collect();
    let mut work = std::collections::VecDeque::<Candidate>::new();
    loop {
        while probes.len() < 8
            && let Some(mut c) = work.pop_front()
        {
            if !pending.insert(c.url.clone()) {
                continue;
            }
            c.manual = manual.contains(&c.url);
            probes.spawn(async move {
                let result = probe(&c).await;
                let url = match &result {
                    Ok(Observation::Visible(d)) if !c.manual => {
                        d.description.description_url.clone()
                    }
                    _ => c.url.clone(),
                };
                (c.url, url, result)
            });
        }
        tokio::select! {
            _ = refresh.tick() => {
                for url in manual.iter().chain(registry.origins.values()) {
                    if !pending.contains(url) && !work.iter().any(|c| &c.url == url) {
                        work.push_back(Candidate { url: url.clone(), manual: manual.contains(url), fallback: None });
                    }
                }
            }
            Some(candidate) = candidates.recv() => {
                if work.len() < 128 && !pending.contains(&candidate.url)
                    && !work.iter().any(|p| p.url == candidate.url) {
                    work.push_back(candidate);
                }
            }
            Some(Ok((candidate, url, result))) = probes.join_next(), if !probes.is_empty() => {
                pending.remove(&candidate);
                registry.observe(&url, result, Instant::now(), clock.now_ms());
            }
            _ = async { if let Some(since)=registry.offline.values().min(){
                tokio::time::sleep_until(*since+GRACE).await;
            } }, if !registry.offline.is_empty() => registry.expire(Instant::now(), GRACE),
        }
        updates.send_if_modified(|old| {
            if *old == registry.devices {
                return false;
            }
            old.clone_from(&registry.devices);
            true
        });
    }
}

fn location(ip: Ipv4Addr, port: u16) -> Option<Url> {
    Url::parse(&format!("http://{ip}:{port}/description.xml")).ok()
}

async fn mdns(source: mpsc::Sender<Candidate>) {
    struct Browser(ServiceDaemon);
    impl Drop for Browser {
        fn drop(&mut self) {
            let _ = self.0.shutdown();
        }
    }
    let Ok(daemon) = ServiceDaemon::new() else {
        return;
    };
    let daemon = Browser(daemon);
    let Ok(events) = daemon.0.browse("_linkplay._tcp.local.") else {
        return;
    };
    while let Ok(event) = events.recv_async().await {
        if let ServiceEvent::ServiceResolved(s) = event {
            for ip in s.get_addresses_v4() {
                if ip.is_loopback() || !Listen::private_on_port(0).admits(ip.into()) {
                    continue;
                }
                if let Some(url) = location(ip, s.get_port()) {
                    let fallback = if s.get_port() == 49152 {
                        None
                    } else {
                        location(ip, 49152)
                    };
                    if source
                        .send(Candidate {
                            url,
                            fallback,
                            manual: false,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

const SEARCH:&[u8]=b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
async fn ssdp(source: mpsc::Sender<Candidate>) {
    let mut interval = tokio::time::interval(PROBE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Ok(Ok(interfaces)) = tokio::task::spawn_blocking(if_addrs::get_if_addrs).await else {
            continue;
        };
        let mut searches = JoinSet::new();
        for i in interfaces {
            if let IpAddr::V4(ip) = i.ip()
                && !ip.is_loopback()
                && Listen::private_on_port(0).admits(ip.into())
            {
                searches.spawn(search(ip, source.clone()));
            }
        }
        while searches.join_next().await.is_some() {}
    }
}

async fn search(interface: Ipv4Addr, source: mpsc::Sender<Candidate>) -> io::Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddrV4::new(interface, 0).into())?;
    socket.set_multicast_if_v4(&interface)?;
    socket.set_nonblocking(true)?;
    let socket = UdpSocket::from_std(socket.into())?;
    socket.send_to(SEARCH, "239.255.255.250:1900").await?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut bytes = [0; 4096];
    while let Ok(packet) = tokio::time::timeout_at(deadline, socket.recv_from(&mut bytes)).await {
        let (n, peer) = packet?;
        let Some(url) = bytes.get(..n).and_then(|b| ssdp_location(b, peer)) else {
            continue;
        };
        if source
            .send(Candidate {
                url,
                manual: false,
                fallback: None,
            })
            .await
            .is_err()
        {
            break;
        }
    }
    Ok(())
}
fn ssdp_location(bytes: &[u8], peer: SocketAddr) -> Option<Url> {
    if !Listen::private_on_port(0).admits(peer.ip()) || peer.ip().is_loopback() {
        return None;
    }
    let mut lines = std::str::from_utf8(bytes).ok()?.lines();
    if lines.next()?.split_whitespace().nth(1) != Some("200") {
        return None;
    }
    let location = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("location"))?
        .1
        .trim();
    let url = Url::parse(location).ok()?;
    (url.scheme() == "http" && url.host_str()?.parse::<IpAddr>().ok()? == peer.ip()).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external::mock::Mock;

    #[tokio::test]
    async fn probes_agree_on_identity_and_hide_slaves_immediately() {
        let mock = Mock::new().await;
        let mut desc = mock.description().await;
        assert!(desc.is_wiim_or_linkplay());
        assert_eq!(desc.friendly_name, "Studio & Hall");
        assert_eq!(desc.av_transport_url.path(), "/upnp/av");
        assert_eq!(desc.rendering_control_url.path(), "/render");
        assert_eq!(
            desc.connection_manager_url.as_ref().unwrap().path(),
            "/connect"
        );
        desc.model_description = "TV".into();
        assert!(!desc.is_wiim_or_linkplay());
        desc.manufacturer = "wIiM".into();
        assert!(desc.is_wiim_or_linkplay());
        let id = external_player_id(&desc.udn);
        assert_eq!(id.to_string(), "bb7a47b5-e9ec-5eb2-bf72-e53aebe2c2df");
        assert_eq!(id, external_player_id(" UUID:test-123 "));
        let candidate = Candidate {
            url: mock.url.clone(),
            fallback: None,
            manual: false,
        };
        let mut reg = Registry::default();
        let now = Instant::now();
        mock.set("SpotifyActive", "1");
        reg.observe(&mock.url, probe(&candidate).await, now, 25);
        assert!(reg.devices[&id].fixed_volume);
        assert_eq!(reg.devices[&id].external_source.as_deref(), Some("Spotify"));
        reg.observe(&mock.url, probe(&candidate).await, now, 50);
        assert_eq!(reg.devices[&id].since_ms, 25);
        reg.observe(&mock.url, Err(Error::Unreachable), now, 75);
        assert!(!reg.devices[&id].reachable);
        reg.expire(now + Duration::from_secs(29), GRACE);
        assert_eq!(reg.devices[&id].since_ms, 75);
        reg.expire(now + GRACE, GRACE);
        assert!(reg.devices.is_empty());
        reg.observe(&mock.url, probe(&candidate).await, now, 100);
        mock.set("SlaveFlag", "1");
        reg.observe(&mock.url, probe(&candidate).await, now, 125);
        assert!(reg.devices.is_empty());
    }

    #[tokio::test]
    async fn only_a_manual_entry_accepts_an_unbranded_device() {
        let mock = Mock::new().await;
        mock.firmware.lock().unwrap().generic = true;
        let mut candidate = Candidate {
            url: mock.url.clone(),
            fallback: None,
            manual: false,
        };
        assert!(matches!(probe(&candidate).await, Err(Error::Invalid)));
        candidate.manual = true;
        assert!(matches!(
            probe(&candidate).await,
            Ok(Observation::Visible(_))
        ));
    }

    #[tokio::test]
    async fn standard_transport_and_position_are_used_when_the_extension_faults() {
        let mock = Mock::new().await;
        mock.firmware.lock().unwrap().standard = true;
        mock.set("TrackURI", "http://127.0.0.1/audio");
        mock.set("RelTime", "01:02:03.45");
        let client = Upnp::new(mock.description().await);
        let info = client.info().await.unwrap();
        assert_eq!(info.state, "STOPPED");
        assert_eq!(info.uri, "http://127.0.0.1/audio");
        assert_eq!(info.position_ms, Some(3723450));
        assert_eq!(info.volume, Some(30));
        assert_eq!(info.muted, Some(false));
        let device = client.device_info().await.unwrap();
        assert_eq!(device.firmware.as_deref(), Some("1.2.3"));
        assert_eq!(device.max_volume.as_deref(), Some("100"));
    }

    #[test]
    fn loopback_does_not_start_browsers_and_ssdp_locations_belong_to_the_responder() {
        assert!(
            ExternalDiscovery::start_for_hub(
                Listen::on_port(0),
                vec![],
                Arc::new(ritornel_engine::SystemClock)
            )
            .is_none()
        );
        let response =
            b"HTTP/1.1 200 OK\r\nLoCaTiOn: http://192.168.1.2:49152/description.xml\r\n\r\n";
        assert!(ssdp_location(response, "192.168.1.2:1900".parse().unwrap()).is_some());
        assert!(ssdp_location(response, "192.168.1.3:1900".parse().unwrap()).is_none());
    }
}
