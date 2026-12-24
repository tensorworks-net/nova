use super::pieces::Swarm;
use crate::{
    extensions, merkle,
    protocol::{err, Block, MAX_BLOCK},
    throttle::Limits,
    BITTORRENT,
};
use futures::{stream, StreamExt};
use librqbit::dht::{DhtBuilder, Id20};
use librqbit_tracker_comms::{TorrentStatsProvider, TrackerComms, TrackerCommsStats, UdpTrackerClient};
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

const REQUEST: usize = 16384;
const MAX_PEERS: usize = 8;
/// Most addresses in a swarm do not answer, so many are tried at the same time.
const CANDIDATES: usize = 96;
const DIALS: usize = 24;
const INTERESTED: &[u8] = &[0, 0, 0, 1, 2];

struct Peer {
    tcp: TcpStream,
    bits: Option<Vec<u8>>,
    unchoked: bool,
    limits: Arc<Limits>,
}
impl Peer {
    fn has(&self, index: u32) -> bool {
        self.bits
            .as_ref()
            .is_none_or(|bits| bits.get(index as usize / 8).is_some_and(|b| b & (128 >> (index % 8)) != 0))
    }
    async fn connect(addr: SocketAddr, swarm: &Swarm, id: &[u8; 20], limits: Arc<Limits>) -> Result<Self, String> {
        let mut tcp = TcpStream::connect(addr).await.map_err(err)?;
        tcp.set_nodelay(true).map_err(err)?;
        let mut hello = [0u8; 68];
        hello[..20].copy_from_slice(b"\x13BitTorrent protocol");
        // BEP 52 truncates the routing hash only.
        hello[28..48].copy_from_slice(&swarm.infohash[..20]);
        hello[48..].copy_from_slice(id);
        tcp.write_all(&hello).await.map_err(err)?;
        let mut reply = [0; 68];
        tcp.read_exact(&mut reply).await.map_err(err)?;
        if hello[..20] != reply[..20] || hello[28..48] != reply[28..48] || reply[48..] == hello[48..] {
            return Err("Wrong swarm".into());
        }
        tcp.write_all(INTERESTED).await.map_err(err)?;
        let mut peer = Self { tcp, bits: None, unchoked: false, limits };
        for _ in 0..64 {
            let msg = peer.message().await?;
            if peer.control(&msg)? && peer.unchoked {
                return Ok(peer);
            }
        }
        Err("Peer did not unchoke".into())
    }
    async fn message(&mut self) -> Result<Vec<u8>, String> {
        let len = self.tcp.read_u32().await.map_err(err)? as usize;
        if len > 512 * 1024 {
            return Err("Oversized peer frame".into());
        }
        let mut msg = vec![0; len];
        self.tcp.read_exact(&mut msg).await.map_err(err)?;
        tokio::time::sleep(self.limits.down().spend(len)).await;
        if msg.first() == Some(&21) {
            if msg.len() != 53 {
                return Err("Invalid hash request".into());
            }
            msg[0] = 23;
            self.tcp.write_u32(53).await.map_err(err)?;
            self.tcp.write_all(&msg).await.map_err(err)?;
        }
        Ok(msg)
    }
    fn control(&mut self, msg: &[u8]) -> Result<bool, String> {
        match msg {
            [0] => self.unchoked = false,
            [1] => self.unchoked = true,
            [4, a, b, c, d] => {
                let index = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
                if let Some(byte) = self.bits.as_mut().and_then(|bits| bits.get_mut(index / 8)) {
                    *byte |= 128 >> (index % 8);
                }
            }
            [5, rest @ ..] if self.bits.is_none() => self.bits = Some(rest.to_vec()),
            [5, ..] => return Err("Duplicate bitfield".into()),
            [7, ..] => return Ok(false),
            _ => {}
        }
        Ok(true)
    }
    async fn piece(&mut self, index: u32, size: usize) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; size];
        let mut seen = vec![false; size.div_ceil(REQUEST)];
        let (mut sent, mut done, mut controls) = (0usize, 0, 0);
        while done < seen.len() {
            while sent < seen.len() && sent < done + 16 {
                let offset = sent * REQUEST;
                let mut msg = [0u8; 17];
                msg[3] = 13;
                msg[4] = 6;
                msg[5..9].copy_from_slice(&index.to_be_bytes());
                msg[9..13].copy_from_slice(&(offset as u32).to_be_bytes());
                msg[13..].copy_from_slice(&((size - offset).min(REQUEST) as u32).to_be_bytes());
                self.tcp.write_all(&msg).await.map_err(err)?;
                sent += 1;
            }
            let msg = self.message().await?;
            if self.control(&msg)? {
                controls += 1;
                if controls > 256 || !self.unchoked {
                    return Err("Peer stopped serving".into());
                }
                continue;
            }
            if msg.len() < 9 || msg[1..5] != index.to_be_bytes() {
                return Err("Unexpected piece".into());
            }
            let offset = u32::from_be_bytes(msg[5..9].try_into().unwrap()) as usize;
            let n = offset / REQUEST;
            if !offset.is_multiple_of(REQUEST) || n >= sent || seen[n] || msg.len() - 9 != (size - offset).min(REQUEST)
            {
                return Err("Invalid piece fragment".into());
            }
            bytes[offset..offset + msg.len() - 9].copy_from_slice(&msg[9..]);
            seen[n] = true;
            done += 1;
        }
        Ok(bytes)
    }
}

// Treat tracker addresses as untrusted even in signed hints.
pub(crate) fn public(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip().to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            a != 0
                && a < 224
                && !ip.is_loopback()
                && !ip.is_private()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && matches!(b, 18 | 19))
                && !(a == 192 && b == 0)
        }
        IpAddr::V6(ip) => (0x2000..0x4000).contains(&ip.segments()[0]) && !matches!(ip.segments()[0], 0x2001 | 0x2002),
    }
}

async fn tracker(text: &str) -> Option<(url::Url, SocketAddr)> {
    let url = url::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "udp") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = (url.host_str()?, url.port_or_known_default()?);
    let addrs = timeout(Duration::from_millis(700), tokio::net::lookup_host(host)).await.ok()?.ok()?;
    let addr = addrs.into_iter().find(|a| public(*a))?;
    Some((url, addr))
}

pub(super) async fn public_trackers(trackers: &[String]) -> Vec<String> {
    let resolved = futures::future::join_all(trackers.iter().take(64).map(|t| tracker(t))).await;
    let pinned = |(mut url, addr): (url::Url, SocketAddr)| {
        if url.scheme() == "udp" {
            url.set_ip_host(addr.ip()).ok()?;
        }
        Some(url.to_string())
    };
    resolved.into_iter().flatten().filter_map(pinned).collect()
}

async fn http_peers(
    client: reqwest::Client,
    mut url: url::Url,
    hash: [u8; 20],
    id: [u8; 20],
    left: u64,
) -> Option<Vec<SocketAddr>> {
    let escape = |b: [u8; 20]| b.iter().map(|v| format!("%{v:02X}")).collect::<String>();
    let original = url.query().map(|q| format!("&{q}")).unwrap_or_default();
    url.set_query(Some(&format!("info_hash={}&peer_id={}&port=4240&uploaded=0&downloaded=0&left={left}&compact=1&numwant=40&event=started{original}",escape(hash),escape(id))));
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = vec![];
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 128 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = crate::bencode::decode(&bytes).ok()?;
    let mut out = vec![];
    for (field, width) in [("peers", 6), ("peers6", 18)] {
        let Some(packed) = value.get(field).and_then(|v| v.as_bytes()) else { continue };
        for addr in packed.chunks_exact(width).take(128) {
            let ip = if width == 6 {
                IpAddr::from(<[u8; 4]>::try_from(&addr[..4]).ok()?)
            } else {
                IpAddr::from(<[u8; 16]>::try_from(&addr[..16]).ok()?)
            };
            out.push(SocketAddr::new(ip, u16::from_be_bytes(addr[width - 2..].try_into().ok()?)));
        }
    }
    Some(out)
}

struct Incomplete(u64);
impl TorrentStatsProvider for Incomplete {
    fn get(&self) -> TrackerCommsStats {
        TrackerCommsStats { total_bytes: self.0, ..Default::default() }
    }
}
#[cfg(test)]
thread_local! { pub(crate) static TEST_PEER: std::cell::Cell<Option<SocketAddr>> = const {std::cell::Cell::new(None)}; }
async fn discover(swarm: &Swarm, id: [u8; 20], limits: &Arc<Limits>) -> Result<Vec<Peer>, String> {
    #[cfg(test)]
    if let Some(addr) = TEST_PEER.get() {
        return Ok(vec![timeout(Duration::from_secs(4), Peer::connect(addr, swarm, &id, limits.clone()))
            .await
            .map_err(err)??]);
    }
    let hash = Id20::new(swarm.infohash[..20].try_into().map_err(err)?);
    let mut sources: Vec<futures::stream::BoxStream<'static, SocketAddr>> = vec![];
    let mut client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy();
    let mut trackers = std::collections::HashSet::new();
    let mut http = vec![];
    let found = swarm.trackers.iter().take(if swarm.private { 1 } else { 8 }).map(|t| tracker(t));
    for (mut url, addr) in futures::future::join_all(found).await.into_iter().flatten() {
        if url.scheme() == "udp" {
            if url.set_ip_host(addr.ip()).is_err() {
                continue;
            }
        } else {
            client = client.resolve(url.host_str().unwrap_or_default(), addr);
            http.push(url);
            continue;
        }
        trackers.insert(url);
    }
    let client = client.timeout(Duration::from_secs(6)).build().map_err(err)?;
    for url in http {
        let rx = stream::once(http_peers(client.clone(), url, hash.0, id, swarm.total))
            .flat_map(|v| stream::iter(v.unwrap_or_default()))
            .boxed();
        sources.push(rx);
    }
    let cancel = tokio_util::sync::CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    if !trackers.is_empty() {
        if let Ok(udp) = UdpTrackerClient::new(cancel, None).await {
            if let Some(rx) = TrackerComms::start(
                hash,
                Id20::new(id),
                trackers,
                Box::new(Incomplete(swarm.total)),
                None,
                4240,
                client,
                udp,
            ) {
                sources.push(rx);
            }
        }
    }
    let mut _dht_guard = None;
    if !swarm.private {
        if let Ok(dht) = DhtBuilder::new().await {
            _dht_guard = Some(dht.cancellation_token().clone().drop_guard());
            sources.push(dht.get_peers(hash, None).boxed());
        }
    }
    let mut seen = std::collections::HashSet::new();
    let incoming = stream::select_all(sources)
        .take(256)
        .filter_map(|addr| futures::future::ready((public(addr) && seen.insert(addr)).then_some(addr)))
        .take(CANDIDATES)
        .map(|addr| timeout(Duration::from_secs(5), Peer::connect(addr, swarm, &id, limits.clone())))
        .buffer_unordered(DIALS);
    tokio::pin!(incoming);
    let mut peers = vec![];
    let until = tokio::time::Instant::now() + Duration::from_secs(12);
    while peers.len() < MAX_PEERS {
        let wait =
            if peers.is_empty() { until } else { until.min(tokio::time::Instant::now() + Duration::from_millis(250)) };
        let Ok(Some(result)) = tokio::time::timeout_at(wait, incoming.next()).await else { break };
        if let Ok(Ok(peer)) = result {
            peers.push(peer);
        }
    }
    Ok(peers)
}

async fn enabled<T>(
    base: &Path,
    cancel: &crate::DownloadCancel,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::pin!(work);
    while extensions::is_enabled(base, BITTORRENT) {
        tokio::select! {
            _=cancel.cancelled()=>return Err(crate::DOWNLOAD_CANCELLED.into()),
            value=&mut work=>return value,
            _=tokio::time::sleep(Duration::from_millis(250))=>{}
        }
    }
    Err("BitTorrent is disabled".into())
}

pub(crate) struct Client {
    cancel: crate::DownloadCancel,
    base: PathBuf,
    rt: tokio::runtime::Runtime,
    peers: Vec<Peer>,
    total: u64,
    unit: u64,
    v2: bool,
}
impl Client {
    pub fn new(base: &Path, swarm: Swarm) -> Result<Self, String> {
        Self::cancellable(base, swarm, crate::DownloadCancel::new())
    }
    pub fn cancellable(base: &Path, swarm: Swarm, cancel: crate::DownloadCancel) -> Result<Self, String> {
        let v2 = swarm.infohash.len() == 32;
        if !(1..=MAX_BLOCK).contains(&swarm.unit)
            || (v2 && (swarm.unit < merkle::LEAF || !swarm.unit.is_power_of_two()))
            || swarm.total == 0
            || swarm.total.div_ceil(swarm.unit) > super::MAX_INFO_SIZE / if v2 { 32 } else { 20 }
            || (!v2 && swarm.infohash.len() != 20)
            || swarm.trackers.len() > 64
            || swarm.trackers.iter().any(|t| t.len() > 512)
        {
            return Err("Invalid swarm hint".into());
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(err)?;
        let peers = rt.block_on(enabled(base, &cancel, discover(&swarm, rand::random(), &Limits::of(base))))?;
        Ok(Self { base: base.into(), rt, peers, total: swarm.total, unit: swarm.unit, v2, cancel })
    }
}
impl crate::bridges::Provider for Client {
    fn observed(&self, ordinal: u64) -> Option<usize> {
        let index = u32::try_from(ordinal).ok()?;
        let mut reports = self.peers.iter().filter(|p| p.bits.is_some()).peekable();
        reports.peek()?;
        Some(reports.filter(|p| p.has(index)).count())
    }
    fn exhausted(&self) -> bool {
        self.peers.is_empty()
    }
    fn fetch(&mut self, ordinal: u64, block: &Block) -> Result<Vec<u8>, String> {
        let index = u32::try_from(ordinal).map_err(err)?;
        if ordinal >= self.total.div_ceil(self.unit) {
            return Err("Invalid piece index".into());
        }
        let remaining = self.total - ordinal * self.unit;
        let invalid = if self.v2 {
            block.algorithm != merkle::ALGORITHM
                || !merkle::valid(&block.digest, block.size)
                || (merkle::LEAF << block.digest[0]) > self.unit
                || (remaining <= self.unit && block.size != remaining)
        } else {
            block.algorithm != "sha1" || block.size != remaining.min(self.unit)
        };
        if invalid {
            return Err("Invalid piece".into());
        }
        let peers = &mut self.peers;
        self.rt.block_on(enabled(&self.base, &self.cancel, async {
            let mut i = 0;
            while i < peers.len() {
                if !peers[i].has(index) {
                    i += 1;
                    continue;
                }
                let limited = peers[i].limits.down().rate().map_or(0, |n| 4 * block.size / n);
                let wait = Duration::from_secs(10 + block.size / 262144 + limited);
                if let Ok(Ok(data)) = timeout(wait, peers[i].piece(index, block.size as usize)).await {
                    if block.verifies(&data) {
                        return Ok(data);
                    }
                }
                peers.swap_remove(i);
            }
            Err("No verified copy of this piece on Nova or sampled swarm peers".into())
        }))
    }
}

#[test]
fn automatic_discovery_excludes_private_targets() {
    for addr in [
        "127.0.0.1:1234",
        "[::1]:80",
        "[::ffff:127.0.0.1]:1234",
        "[fe80::1]:80",
        "192.168.1.1:80",
        "169.254.169.254:80",
        "10.0.0.1:1",
        "1.1.1.1:0",
    ] {
        assert!(!public(addr.parse().unwrap()));
    }
}

#[tokio::test]
async fn managed_client_only_gets_public_trackers() {
    let hostile = [
        "http://127.0.0.1:8080/admin",
        "http://169.254.169.254/latest/meta-data",
        "udp://192.168.1.1:53",
        "http://user:pass@1.1.1.1/announce",
        "file:///etc/passwd",
        "not a url",
    ];
    let mut list = hostile.map(String::from).to_vec();
    list.push("udp://1.1.1.1:6969/announce".into());
    assert_eq!(public_trackers(&list).await, ["udp://1.1.1.1:6969/announce"]);
}

#[tokio::test]
async fn compact_tracker_is_bounded_and_preserves_binary_ids() {
    for oversized in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("http://{}/announce?key=local", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") && header.len() < 8192 {
                header.push(tcp.read_u8().await.unwrap());
            }
            let text = String::from_utf8(header).unwrap();
            assert!(text.contains("info_hash=%FF%FF"));
            assert!(text.contains("&key=local"));
            let reply = if oversized { vec![1; 131073] } else { b"d5:peers6:\x7f\0\0\x01\x1a\xe1e".to_vec() };
            tcp.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len()).as_bytes())
                .await
                .unwrap();
            tcp.write_all(&reply).await.unwrap();
        });
        let answer =
            http_peers(reqwest::Client::builder().no_proxy().build().unwrap(), url, [255; 20], [1; 20], 123).await;
        server.await.unwrap();
        if oversized {
            assert!(answer.is_none());
        } else {
            assert_eq!(answer.unwrap(), ["127.0.0.1:6881".parse::<SocketAddr>().unwrap()]);
        }
    }
}
