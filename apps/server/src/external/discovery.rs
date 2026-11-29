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
pub(crate) struct Device {
    pub player_id: Id,
    pub control: Upnp,
    pub fixed_volume: bool,
    pub external_source: Option<String>,
    /// The device's own volume, 0 to 100, and mute, as last probed.
    pub volume: Option<u8>,
    pub muted: Option<bool>,
    pub reachable: bool,
    /// When the current reachability began, in Unix milliseconds.
    pub since_ms: i64,
}
pub(crate) type Devices = BTreeMap<Id, Device>;

/// Dropping the registry stops the browsers, probes and timers it owns.
#[derive(Debug)]
pub(crate) struct ExternalDiscovery {
    task: tokio::task::JoinHandle<()>,
}
impl Drop for ExternalDiscovery {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ExternalDiscovery {
    /// Multicast is for a hub on the private network. One on loopback probes
    /// only the devices it was given, and with none there is nothing to do.
    pub(crate) fn start_for_hub(
        listen: Listen,
        manual: Vec<Url>,
        clock: Arc<dyn Clock>,
        updates: watch::Sender<Devices>,
    ) -> Option<Self> {
        let browse = listen.is_private();
        if !browse && manual.is_empty() {
            return None;
        }
        let task = tokio::spawn(discover(browse, manual, clock, updates));
        Some(Self { task })
    }
}

#[derive(Clone)]
struct Candidate {
    url: Url,
    fallback: Option<Url>,
    manual: bool,
}

struct Observation {
    url: Url,
    id: Id,
    // A parsed description establishes the identity even if its controls fail.
    device: Result<Option<Device>, Error>,
}

async fn probe(c: &Candidate, known: &watch::Sender<Devices>) -> Result<Observation, Error> {
    let desc = match fetch_description(c.url.clone()).await {
        Err(Error::Unreachable) if c.fallback.is_some() => {
            fetch_description(c.fallback.clone().ok_or(Error::Invalid)?).await?
        }
        result => result?,
    };
    let id = external_player_id(&desc.udn);
    Ok(Observation {
        url: desc.description_url.clone(),
        id,
        device: inspect(desc, id, c.manual, known).await,
    })
}

async fn inspect(
    desc: Description,
    id: Id,
    manual: bool,
    known: &watch::Sender<Devices>,
) -> Result<Option<Device>, Error> {
    if !manual && !desc.is_wiim_or_linkplay() {
        return Err(Error::Invalid);
    }
    let upnp = match known.borrow().get(&id) {
        Some(previous) => previous.control.at(desc),
        None => Upnp::new(desc),
    };
    let info = upnp.info().await?;
    if info.slave {
        return Ok(None);
    }
    let fixed_volume = upnp
        .device_info()
        .await
        .ok()
        .and_then(|i| i.volume_control)
        .is_some_and(|v| v != "0");
    Ok(Some(Device {
        player_id: id,
        control: upnp,
        fixed_volume,
        external_source: info.external_source(),
        volume: info.volume,
        muted: info.muted,
        reachable: true,
        since_ms: 0,
    }))
}

#[derive(Default)]
struct Registry {
    devices: Devices,
    offline: BTreeMap<Id, Instant>,
    origins: BTreeMap<Id, Url>,
    manual: HashSet<Url>,
}
impl Registry {
    fn observe(&mut self, url: &Url, result: Result<Observation, Error>, now: Instant, ms: i64) {
        let observed = match result {
            Ok(observed) => observed,
            Err(error) => return self.probe_failed(url, error, now, ms),
        };
        let id = observed.id;
        let url = observed.url;
        // A verified identity change withdraws the old endpoint even if the
        // new device is hidden or its controls fail.
        if let Some(previous) = self
            .origins
            .iter()
            .find_map(|(old, origin)| (*old != id && *origin == url).then_some(*old))
        {
            self.remove(previous);
        }
        let mut device = match observed.device {
            Ok(Some(device)) => device,
            Ok(None) => return self.remove(id),
            Err(error) => return self.probe_failed(&url, error, now, ms),
        };
        // Keep the manual URL while it answers. Equal priority aliases
        // have a deterministic order independent of probe completion.
        let priority = |url: &Url| !self.manual.contains(url);
        if let Some(old) = self.origins.get(&id)
            && !self.offline.contains_key(&id)
            && (priority(old), old) < (priority(&url), &url)
        {
            return;
        }
        self.offline.remove(&id);
        self.origins.insert(id, url);
        device.since_ms = self
            .devices
            .get(&id)
            .filter(|d| d.reachable)
            .map_or(ms, |d| d.since_ms);
        self.devices.insert(id, device);
    }
    fn probe_failed(&mut self, url: &Url, error: Error, now: Instant, ms: i64) {
        tracing::debug!(%error, "renderer discovery probe failed");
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
    fn remove(&mut self, id: Id) {
        self.devices.remove(&id);
        self.offline.remove(&id);
        self.origins.remove(&id);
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

async fn discover(
    browse: bool,
    manual: Vec<Url>,
    clock: Arc<dyn Clock>,
    updates: watch::Sender<Devices>,
) {
    let (source, mut candidates) = mpsc::channel(128);
    let mut browsers = JoinSet::new();
    if browse {
        browsers.spawn(mdns(source.clone()));
        browsers.spawn(ssdp(source));
    }
    let mut refresh = tokio::time::interval(PROBE_INTERVAL);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut registry = Registry {
        manual: manual.into_iter().collect(),
        ..Default::default()
    };
    let mut pending = HashSet::new();
    let mut probes = JoinSet::new();
    let mut work = std::collections::VecDeque::<Candidate>::new();
    loop {
        while probes.len() < 8
            && let Some(mut c) = work.pop_front()
        {
            if !pending.insert(c.url.clone()) {
                continue;
            }
            c.manual = registry.manual.contains(&c.url);
            let known = updates.clone();
            probes.spawn(async move {
                let result = probe(&c, &known).await;
                (c.url, result)
            });
        }
        tokio::select! {
            _ = refresh.tick() => {
                for url in registry.manual.iter().chain(registry.origins.values()) {
                    if !pending.contains(url) && !work.iter().any(|c| &c.url == url) {
                        work.push_back(Candidate { url: url.clone(), manual: registry.manual.contains(url), fallback: None });
                    }
                }
            }
            Some(candidate) = candidates.recv() => {
                if work.len() < 128 && !pending.contains(&candidate.url)
                    && !work.iter().any(|p| p.url == candidate.url) {
                    work.push_back(candidate);
                }
            }
            Some(Ok((url, result))) = probes.join_next(), if !probes.is_empty() => {
                pending.remove(&url);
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
    let daemon = match ServiceDaemon::new() {
        Ok(d) => Browser(d),
        Err(error) => {
            tracing::warn!(%error, "could not start mDNS discovery");
            return;
        }
    };
    let mut events = match daemon.0.browse("_linkplay._tcp.local.") {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(%error, "could not browse LinkPlay services");
            return;
        }
    };
    let mut resolved = MdnsServices::default();
    let mut refresh = tokio::time::interval(PROBE_INTERVAL);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut empty_ticks = 0u32;
    loop {
        let candidates = tokio::select! {
            _ = refresh.tick() => {
                let candidates = resolved.candidates();
                if candidates.is_empty() {
                    empty_ticks = empty_ticks.saturating_add(1);
                    // Restart the browse a few times while nothing has answered yet so
                    // delayed permission prompts (such as macOS Local Network privacy)
                    // recover promptly without defeating mdns-sd's backoff forever on
                    // networks with no LinkPlay devices.
                    if matches!(empty_ticks, 3 | 6 | 12 | 30)
                        && let Ok(fresh) = daemon.0.browse("_linkplay._tcp.local.")
                    {
                        events = fresh;
                    }
                } else {
                    empty_ticks = 0;
                }
                candidates
            }
            event = events.recv_async() => match event {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    let port = service.get_port();
                    let candidates = service.get_addresses_v4().into_iter()
                        .filter(|ip| !ip.is_loopback() && Listen::private_on_port(0).admits((*ip).into()))
                        .filter_map(|ip| Some(Candidate {
                            url: location(ip, port)?,
                            fallback: if port == 49152 { None } else { location(ip, 49152) },
                            manual: false,
                        }))
                        .collect::<Vec<_>>();
                    resolved.update(service.get_fullname(), candidates.clone());
                    candidates
                }
                Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                    resolved.update(&name, Vec::new());
                    continue;
                }
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(%error, "mDNS discovery stopped");
                    return;
                }
            }
        };
        for c in candidates {
            if source.send(c).await.is_err() {
                return;
            }
        }
    }
}

/// An mDNS record lives until removal, independently of HTTP probe failures.
#[derive(Default)]
struct MdnsServices(BTreeMap<String, Vec<Candidate>>);
impl MdnsServices {
    fn update(&mut self, name: &str, candidates: Vec<Candidate>) {
        if candidates.is_empty() {
            self.0.remove(name);
        } else {
            self.0.insert(name.into(), candidates);
        }
    }
    fn candidates(&self) -> Vec<Candidate> {
        self.0.values().flatten().cloned().collect()
    }
}

const SEARCH:&[u8]=b"M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
async fn ssdp(source: mpsc::Sender<Candidate>) {
    let mut interval = tokio::time::interval(PROBE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let interfaces = match tokio::task::spawn_blocking(if_addrs::get_if_addrs).await {
            Ok(Ok(interfaces)) => interfaces,
            result => {
                tracing::warn!(?result, "could not enumerate SSDP interfaces");
                continue;
            }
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
        while let Some(result) = searches.join_next().await {
            if let Ok(Err(error)) = result {
                tracing::debug!(%error, "SSDP interface search failed");
            }
        }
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
        let known = watch::channel(Devices::new()).0;
        let now = Instant::now();
        mock.set("PlayMedium", "SPOTIFY");
        mock.set("SpotifyActive", "1");
        reg.observe(&mock.url, probe(&candidate, &known).await, now, 25);
        assert!(reg.devices[&id].fixed_volume);
        assert_eq!(reg.devices[&id].external_source.as_deref(), Some("Spotify"));
        reg.observe(&mock.url, probe(&candidate, &known).await, now, 50);
        assert_eq!(reg.devices[&id].since_ms, 25);
        reg.observe(&mock.url, Err(Error::Unreachable), now, 75);
        assert!(!reg.devices[&id].reachable);
        reg.expire(now + Duration::from_secs(29), GRACE);
        assert_eq!(reg.devices[&id].since_ms, 75);
        reg.expire(now + GRACE, GRACE);
        assert!(reg.devices.is_empty());
        reg.observe(&mock.url, probe(&candidate, &known).await, now, 100);
        mock.set("SlaveFlag", "1");
        reg.observe(&mock.url, probe(&candidate, &known).await, now, 125);
        assert!(reg.devices.is_empty());
    }

    #[tokio::test]
    async fn only_a_manual_entry_accepts_an_unbranded_device() {
        let mock = Mock::new().await;
        mock.firmware.lock().unwrap().generic = true;
        let known = watch::channel(Devices::new()).0;
        let mut candidate = Candidate {
            url: mock.url.clone(),
            fallback: None,
            manual: false,
        };
        assert!(matches!(
            probe(&candidate, &known).await.unwrap().device,
            Err(Error::Invalid)
        ));
        candidate.manual = true;
        assert!(matches!(
            probe(&candidate, &known).await.unwrap().device,
            Ok(Some(_))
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

    #[tokio::test]
    async fn mdns_candidates_survive_failed_probes_and_expiry_until_service_removal() {
        let mock = Mock::new().await;
        let name = "speaker._linkplay._tcp.local.";
        let mut resolved = MdnsServices::default();
        resolved.update(
            name,
            vec![Candidate {
                url: mock.url.clone(),
                fallback: None,
                manual: false,
            }],
        );
        let mut registry = Registry::default();
        let known = watch::channel(Devices::new()).0;
        let now = Instant::now();
        for ms in [0, 100, 200, 30300] {
            let candidates = resolved.candidates();
            let [candidate] = candidates.as_slice() else {
                panic!("lost mDNS candidate")
            };
            let result = if ms == 0 || ms == 200 {
                Err(Error::Unreachable)
            } else {
                probe(candidate, &known).await
            };
            registry.observe(
                &candidate.url,
                result,
                now + Duration::from_millis(ms),
                ms as i64,
            );
            if ms == 200 {
                assert!(!registry.devices.values().next().unwrap().reachable);
                registry.expire(now + Duration::from_millis(ms) + GRACE, GRACE);
                assert!(registry.devices.is_empty());
            }
        }
        assert!(registry.devices.values().next().unwrap().reachable);
        resolved.update(name, Vec::new());
        assert!(resolved.candidates().is_empty());
    }

    #[tokio::test]
    async fn manual_alias_is_stable_and_discovery_shares_the_learned_transport_dialect() {
        let manual = Mock::new().await;
        let automatic = Mock::new().await;
        manual.firmware.lock().unwrap().standard = true;
        let mut registry = Registry {
            manual: HashSet::from([manual.url.clone()]),
            ..Default::default()
        };
        let known = watch::channel(Devices::new()).0;
        for mock in [&manual, &automatic, &manual, &automatic] {
            let candidate = Candidate {
                url: mock.url.clone(),
                fallback: None,
                manual: mock.url == manual.url,
            };
            let observed = probe(&candidate, &known).await;
            registry.observe(&mock.url, observed, Instant::now(), 0);
            known.send_replace(registry.devices.clone());
            let device = registry.devices.values().next().unwrap();
            assert_eq!(device.control.device.description_url, manual.url);
            assert_eq!(device.external_source, None);
            device.control.info().await.unwrap();
        }
        let count = manual
            .firmware
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(n, _)| n == "GetInfoEx")
            .count();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn a_transient_fault_on_a_known_extended_device_only_falls_back_once() {
        let mock = Mock::new().await;
        let client = Upnp::new(mock.description().await);
        mock.set("SpotifyActive", "1");
        assert!(client.info().await.unwrap().spotify_active);
        mock.firmware.lock().unwrap().standard = true;
        assert!(!client.info().await.unwrap().spotify_active);
        mock.firmware.lock().unwrap().standard = false;
        assert!(client.info().await.unwrap().spotify_active);
    }

    #[tokio::test]
    async fn a_reassigned_description_url_is_withdrawn_from_the_previous_player() {
        let mock = Mock::new().await;
        let candidate = Candidate {
            url: mock.url.clone(),
            fallback: None,
            manual: false,
        };
        let known = watch::channel(Devices::new()).0;
        let prior = Id::from_bytes([2; 16]);
        for hidden in [true, false] {
            let mut registry = Registry::default();
            let mut old = mock.device().await;
            let new_id = old.player_id;
            old.player_id = prior;
            registry.devices.insert(prior, old);
            registry.origins.insert(prior, mock.url.clone());
            mock.set("SlaveFlag", if hidden { "1" } else { "0" });
            registry.observe(
                &mock.url,
                probe(&candidate, &known).await,
                Instant::now(),
                20,
            );
            assert!(!registry.devices.contains_key(&prior));
            assert!(!registry.origins.contains_key(&prior));
            assert_eq!(registry.devices.contains_key(&new_id), !hidden);
        }
    }

    #[tokio::test]
    async fn loopback_probes_only_what_it_was_given() {
        let start = |manual| {
            let (updates, devices) = watch::channel(Devices::default());
            let clock = Arc::new(ritornel_engine::SystemClock);
            let running =
                ExternalDiscovery::start_for_hub(Listen::on_port(0), manual, clock, updates);
            (running, devices)
        };
        assert!(start(vec![]).0.is_none());
        let mock = Mock::new().await;
        let (running, mut devices) = start(vec![mock.url.clone()]);
        assert!(running.is_some());
        let found = devices.wait_for(|devices| !devices.is_empty()).await;
        let device = found.unwrap().values().next().unwrap().clone();
        assert_eq!((device.volume, device.muted), (Some(30), Some(false)));
    }

    #[test]
    fn ssdp_locations_belong_to_the_responder() {
        let response =
            b"HTTP/1.1 200 OK\r\nLoCaTiOn: http://192.168.1.2:49152/description.xml\r\n\r\n";
        assert!(ssdp_location(response, "192.168.1.2:1900".parse().unwrap()).is_some());
        assert!(ssdp_location(response, "192.168.1.3:1900".parse().unwrap()).is_none());
    }
}
