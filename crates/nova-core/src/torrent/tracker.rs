//! Announcements for Nova's piece client, magnet resolver and seeder.
use super::{discovery::Binding, swarm};
use crate::TorrentSettings;
use futures::{stream, StreamExt};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::time::timeout;
use url::Url;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Event {
    Update = 0,
    Completed = 1,
    #[default]
    Started = 2,
    Stopped = 3,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Announce {
    pub hash: [u8; 20],
    pub id: [u8; 20],
    pub port: u16,
    pub left: u64,
    pub uploaded: u64,
    pub downloaded: u64,
    pub event: Event,
}
impl Announce {
    fn want(self) -> u32 {
        if matches!(self.event, Event::Stopped | Event::Completed) {
            0
        } else {
            100
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Endpoint {
    url: Url,
    // Only a proxy may resolve an unpinned hostname on our behalf.
    address: Option<SocketAddr>,
}

impl Endpoint {
    async fn ask(&self, policy: &TorrentSettings, ask: Announce) -> Option<(Vec<SocketAddr>, u64)> {
        if self.url.scheme() == "udp" {
            return timeout(Duration::from_secs(6), udp(&policy.connection, self.address?, &self.url, ask))
                .await
                .ok()?;
        }
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        let mut builder = policy.connection.http(builder).ok()?;
        if let Some(addr) = self.address {
            builder = builder.resolve(self.url.host_str()?, addr);
        } else if !policy.proxied() {
            return None;
        }
        let client = builder.timeout(Duration::from_secs(12)).build().ok()?;
        http_peers(client, self.url.clone(), ask).await
    }
}

async fn endpoints(policy: &TorrentSettings, trackers: &[String]) -> Vec<Endpoint> {
    if policy.proxied() {
        // SOCKS5h delegates tracker DNS to the proxy. Never try UDP as a fallback.
        return trackers
            .iter()
            .filter_map(|s| swarm::proxy_tracker(s))
            .filter(|u| {
                !policy.filter_trackers
                    || !u
                        .host_str()
                        .and_then(|s| s.trim_matches(['[', ']']).parse().ok())
                        .is_some_and(|ip| policy.blocked(SocketAddr::new(ip, 1)))
            })
            .take(64)
            .map(|url| Endpoint { url, address: None })
            .collect();
    }
    swarm::resolved(trackers, policy)
        .await
        .into_iter()
        .map(|(url, addr)| Endpoint { url, address: Some(addr) })
        .collect()
}

/// Keep the same peer identity across retries. Only send terminal events to
/// trackers that accepted this session, including a private tracker failover.
#[derive(Default)]
pub(super) struct Session {
    active: Vec<Endpoint>,
    pub count: usize,
    pub next: Option<Instant>,
}

impl Session {
    pub fn started(&self) -> bool {
        !self.active.is_empty()
    }

    pub async fn announce(
        &mut self,
        policy: &TorrentSettings,
        trackers: &[String],
        private: bool,
        ask: Announce,
    ) -> Result<(Vec<SocketAddr>, Duration), String> {
        let mut targets = endpoints(policy, trackers).await;
        self.count = targets.len();
        if targets.is_empty() {
            return Err(if policy.proxied() {
                "This connection needs an HTTP or HTTPS tracker for this torrent."
            } else {
                "No reachable tracker on the selected connection."
            }
            .into());
        }
        // Bound memory across long-running seeds when a hostname rotates
        // through many addresses. A hostname still identifies one HTTP tracker.
        self.active.retain(|old| targets.iter().any(|new| old.url == new.url));
        let active = self.active.clone();
        if private {
            targets.sort_by_key(|t| !active.iter().any(|a| a.url == t.url));
        }
        let answers = stream::iter(targets)
            .map(|target| {
                let event = if active.iter().any(|a| a.url == target.url) { Event::Update } else { Event::Started };
                async move {
                    let reply = target.ask(policy, Announce { event, ..ask }).await?;
                    Some((target, reply))
                }
            })
            .buffer_unordered(if private { 1 } else { 12 });
        tokio::pin!(answers);
        let mut interval = None;
        let mut peers = vec![];
        let mut seen = HashSet::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let deadline = if peers.is_empty() {
                until
            } else {
                until.min(tokio::time::Instant::now() + Duration::from_millis(500))
            };
            let Ok(Some(answer)) = tokio::time::timeout_at(deadline, answers.next()).await else { break };
            let Some((target, (found, seconds))) = answer else { continue };
            self.active.retain(|old| !private && old.url != target.url);
            self.active.push(target);
            interval = Some(seconds.max(interval.unwrap_or(60)));
            peers.extend(found.into_iter().filter(|&p| swarm::public(p) && !policy.blocked(p) && seen.insert(p)));
            if private {
                break;
            }
        }
        let seconds = interval.ok_or("No tracker answered on the selected route.")?;
        let interval = Duration::from_secs(seconds.min(24 * 3600));
        self.next = Some(Instant::now() + interval);
        Ok((peers, interval))
    }

    pub async fn finish(&self, policy: &TorrentSettings, ask: Announce, complete: bool) {
        let finish = stream::iter(&self.active).for_each_concurrent(12, |target| async move {
            if complete {
                let _ = timeout(
                    Duration::from_millis(1200),
                    target.ask(policy, Announce { event: Event::Completed, ..ask }),
                )
                .await;
            }
            let _ = target.ask(policy, Announce { event: Event::Stopped, ..ask }).await;
        });
        let _ = timeout(Duration::from_secs(2), finish).await;
    }
}

// BEP 15. A connected UDP socket pins both replies to the validated
// endpoint. The library's UDP tracker client always binds a wildcard.
async fn udp(
    route: &crate::ConnectionSettings,
    addr: SocketAddr,
    url: &Url,
    ask: Announce,
) -> Option<(Vec<SocketAddr>, u64)> {
    let binding = Binding::new(route, Some(addr.is_ipv4())).ok()?;
    let bound = librqbit_dualstack_sockets::UdpSocket::bind_udp(binding.addr, binding.opts()).ok()?;
    let socket = bound.socket();
    socket.connect(addr).await.ok()?;
    let mut packet = Vec::with_capacity(128);
    packet.extend(0x41727101980u64.to_be_bytes());
    packet.extend(0u32.to_be_bytes());
    packet.extend(rand::random::<[u8; 4]>());
    socket.send(&packet).await.ok()?;
    let mut reply = vec![0u8; 65536];
    if socket.recv(&mut reply).await.ok()? < 16 || reply[..8] != packet[8..16] {
        return None;
    }
    packet.clear();
    packet.extend_from_slice(&reply[8..16]);
    packet.extend(1u32.to_be_bytes());
    packet.extend(rand::random::<[u8; 4]>());
    packet.extend(ask.hash);
    packet.extend(ask.id);
    packet.extend(ask.downloaded.to_be_bytes());
    packet.extend(ask.left.to_be_bytes());
    packet.extend(ask.uploaded.to_be_bytes());
    packet.extend((ask.event as u32).to_be_bytes());
    packet.extend(0u32.to_be_bytes());
    packet.extend_from_slice(&ask.id[16..]);
    packet.extend(ask.want().to_be_bytes());
    packet.extend(ask.port.to_be_bytes());
    // BEP 41 URLData includes tracker path and any private passkey.
    for chunk in url[url::Position::BeforePath..url::Position::AfterQuery].as_bytes().chunks(255) {
        packet.extend([2, chunk.len() as u8]);
        packet.extend_from_slice(chunk);
    }
    socket.send(&packet).await.ok()?;
    let n = socket.recv(&mut reply).await.ok()?;
    if n < 20 || reply[..8] != packet[8..16] {
        return None;
    }
    let seconds = u32::from_be_bytes(reply[8..12].try_into().ok()?);
    let peers = compact(&reply[20..n], if addr.is_ipv4() { 6 } else { 18 }).collect();
    Some((peers, seconds.into()))
}
pub(super) async fn http_peers(
    client: reqwest::Client,
    mut url: url::Url,
    ask: Announce,
) -> Option<(Vec<SocketAddr>, u64)> {
    let Announce { hash, id, port, left, uploaded, downloaded, event } = ask;
    let event = match event {
        Event::Started => "&event=started",
        Event::Update => "",
        Event::Completed => "&event=completed",
        Event::Stopped => "&event=stopped",
    };
    let want = ask.want();
    let escape = |b: [u8; 20]| b.iter().map(|v| format!("%{v:02X}")).collect::<String>();
    let original = url.query().map(|q| format!("&{q}")).unwrap_or_default();
    url.set_query(Some(&format!(
        "info_hash={}&peer_id={}&port={port}&uploaded={uploaded}&downloaded={downloaded}\
         &left={left}&compact=1&numwant={want}{event}{original}",
        escape(hash),
        escape(id)
    )));
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 128 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = crate::bencode::decode(&bytes).ok()?;
    if value.get("failure reason").is_some() {
        return None;
    }
    let seconds = |key| value.get(key).and_then(|v| v.as_int()).and_then(|n| u64::try_from(n).ok());
    let interval = seconds("interval").unwrap_or(1800).max(seconds("min interval").unwrap_or(0));
    let mut out = vec![];
    if let Some(list) = value.get("peers").and_then(|v| v.as_list()) {
        out.extend(list.iter().take(256).filter_map(|p| {
            let ip = p.get("ip")?.as_str()?.parse().ok()?;
            let port = u16::try_from(p.get("port")?.as_int()?).ok()?;
            Some(SocketAddr::new(ip, port))
        }));
    }
    for (field, width) in [("peers", 6), ("peers6", 18)] {
        let Some(packed) = value.get(field).and_then(|v| v.as_bytes()) else { continue };
        out.extend(compact(packed, width));
    }
    Some((out, interval))
}

fn compact(packed: &[u8], width: usize) -> impl Iterator<Item = SocketAddr> + '_ {
    packed.chunks_exact(width).take(256).filter_map(move |addr| {
        let ip = if width == 6 {
            IpAddr::from(<[u8; 4]>::try_from(&addr[..4]).ok()?)
        } else {
            IpAddr::from(<[u8; 16]>::try_from(&addr[..16]).ok()?)
        };
        Some(SocketAddr::new(ip, u16::from_be_bytes(addr[width - 2..].try_into().ok()?)))
    })
}

#[tokio::test]
async fn udp_tracker_uses_bound_address_and_reports_session_counters() {
    let local = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = local.local_addr().unwrap();
    let url = Url::parse(&format!("udp://{addr}/announce?key=local")).unwrap();
    let mut route = crate::ConnectionSettings { bind_ip: Some(addr.ip()), ..Default::default() };
    let ask = Announce {
        hash: [7; 20],
        id: [8; 20],
        port: 1234,
        downloaded: 300,
        left: 0,
        uploaded: 40,
        event: Event::Completed,
    };
    let server = tokio::spawn(async move {
        let mut packet = [0u8; 256];
        let (n, from) = local.recv_from(&mut packet).await.unwrap();
        assert_eq!(from.ip(), addr.ip());
        assert_eq!(n, 16);
        assert_eq!(packet[..8], 0x41727101980u64.to_be_bytes());
        let mut response = packet[8..16].to_vec();
        response.extend(123u64.to_be_bytes());
        local.send_to(&response, from).await.unwrap();
        let (n, peer) = local.recv_from(&mut packet).await.unwrap();
        assert_eq!(peer, from);
        assert_eq!(packet[..8], 123u64.to_be_bytes());
        assert_eq!(packet[8..12], 1u32.to_be_bytes());
        assert_eq!(packet[16..36], ask.hash);
        assert_eq!(packet[36..56], ask.id);
        assert_eq!(packet[56..64], 300u64.to_be_bytes());
        assert_eq!(packet[64..72], 0u64.to_be_bytes());
        assert_eq!(packet[72..80], 40u64.to_be_bytes());
        assert_eq!(packet[80..84], 1u32.to_be_bytes());
        assert_eq!(packet[96..98], 1234u16.to_be_bytes());
        assert_eq!(&packet[100..n], b"/announce?key=local");
        let mut response = packet[8..16].to_vec();
        response.extend(120u32.to_be_bytes());
        response.extend([0; 8]);
        response.extend([1, 1, 1, 1, 0x1a, 0xe1]);
        local.send_to(&response, from).await.unwrap();
    });
    let got = timeout(Duration::from_secs(3), udp(&route, addr, &url, ask)).await.unwrap().unwrap();
    server.await.unwrap();
    assert_eq!(got, (vec!["1.1.1.1:6881".parse().unwrap()], 120));
    route.proxy = Some("127.0.0.1:1080".into());
    assert!(udp(&route, addr, &url, ask).await.is_none());
    route.proxy = None;
    route.interface = "nova-no-such-device".into();
    assert!(Binding::new(&route, None).is_err());
}
