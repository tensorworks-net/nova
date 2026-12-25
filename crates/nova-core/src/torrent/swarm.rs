use super::pieces::Swarm;
use crate::{
    extensions, merkle,
    protocol::{err, Block, MAX_BLOCK},
    throttle::Limits,
    BITTORRENT,
};
use futures::{
    future::BoxFuture,
    stream::{self, FuturesUnordered},
    StreamExt,
};
use librqbit::dht::{DhtBuilder, Id20};
use librqbit_tracker_comms::{TorrentStatsProvider, TrackerComms, TrackerCommsStats, UdpTrackerClient};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    time::timeout,
};

pub(super) const HELLO: &[u8; 20] = b"\x13BitTorrent protocol";
const REQUEST: usize = 16384;
/// Requests that a peer has to work on at a time. Most clients take 250.
const WINDOW: usize = 128;
/// How long a peer may send nothing.
const STALL: Duration = Duration::from_secs(15);
/// What one peer is asked for together. It grows for peers that need less than `QUICK` for it.
const BATCH: u64 = 1024 * 1024;
const LARGE: u64 = 16 * 1024 * 1024;
const QUICK: Duration = Duration::from_secs(3);
const DAMAGED: &str = "Damaged piece";
/// How often to look for peers again after all connections were lost.
const RETRIES: u32 = 4;
/// When another peer is asked for the piece that is needed next.
const LATE: Duration = Duration::from_secs(4);
/// Data that may be ahead of the piece that is needed next.
const AHEAD: u64 = 64 * 1024 * 1024;
const MAX_PEERS: usize = 8;
/// Most addresses in a swarm do not answer, so many are tried at the same time.
const CANDIDATES: usize = 96;
const DIALS: usize = 24;
const INTERESTED: &[u8] = &[0, 0, 0, 1, 2];

struct Peer {
    tcp: TcpStream,
    id: [u8; 20],
    bits: Option<Vec<u8>>,
    unchoked: bool,
    limits: Arc<Limits>,
    batch: u64,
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
        hello[..20].copy_from_slice(HELLO);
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
        let mut peer =
            Self { tcp, id: reply[48..].try_into().map_err(err)?, bits: None, unchoked: false, limits, batch: BATCH };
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
        self.limits.down().pay(len).await;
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
    /// Get pieces without waiting for one before asking for the next. Each is passed on once it was checked.
    async fn pieces(&mut self, wanted: &[(u64, Block)], done: &UnboundedSender<Piece>) -> Result<(), String> {
        // How much is missing of each piece, and what arrived of it.
        let mut pieces: Vec<_> = wanted.iter().map(|(_, b)| (b.size as usize, vec![])).collect();
        let blocks: Vec<_> = wanted
            .iter()
            .enumerate()
            .flat_map(|(n, (_, b))| (0..b.size as usize).step_by(REQUEST).map(move |offset| (n, offset)))
            .collect();
        let mut seen = vec![false; blocks.len()];
        // All blocks before the first have arrived.
        let (mut sent, mut count, mut first, mut controls) = (0usize, 0, 0, 0);
        while count < blocks.len() {
            let mut requests = vec![];
            while sent < blocks.len() && sent < count + WINDOW {
                let (n, offset) = blocks[sent];
                let (index, size) = (wanted[n].0 as u32, wanted[n].1.size as usize);
                requests.extend([0, 0, 0, 13, 6]);
                for field in [index, offset as u32, (size - offset).min(REQUEST) as u32] {
                    requests.extend(field.to_be_bytes());
                }
                sent += 1;
            }
            let limited = self.limits.down().rate().map_or(0, |n| 4 * (WINDOW * REQUEST) as u64 / n);
            let msg = timeout(STALL + Duration::from_secs(limited), async {
                self.tcp.write_all(&requests).await.map_err(err)?;
                self.message().await
            });
            let msg = msg.await.map_err(err)??;
            if self.control(&msg)? {
                controls += 1;
                if controls > 256 || !self.unchoked {
                    return Err("Peer stopped serving".into());
                }
                continue;
            }
            if msg.len() < 9 {
                return Err("Unexpected piece".into());
            }
            controls = 0;
            let field = |i: usize| u32::from_be_bytes(msg[i..i + 4].try_into().unwrap());
            let (index, offset) = (field(1), field(5) as usize);
            let block = (first..sent).find(|&b| (wanted[blocks[b].0].0 as u32, blocks[b].1) == (index, offset));
            let block = block.filter(|&b| !seen[b]).ok_or("Unexpected piece")?;
            seen[block] = true;
            while seen.get(first) == Some(&true) {
                first += 1;
            }
            let n = blocks[block].0;
            let (ordinal, expected) = &wanted[n];
            let (left, data) = &mut pieces[n];
            data.resize(expected.size as usize, 0);
            let end = data.len().min(offset + REQUEST);
            if msg.len() - 9 != end - offset {
                return Err("Invalid piece fragment".into());
            }
            data[offset..end].copy_from_slice(&msg[9..]);
            *left -= end - offset;
            if *left == 0 {
                if !expected.verifies(data) {
                    return Err(DAMAGED.into());
                }
                let _ = done.send((*ordinal, std::mem::take(data)));
            }
            count += 1;
        }
        Ok(())
    }
}

/// How long to wait before a peer is called. One that has both kinds of addresses gets two calls. If their greetings
/// cross, both sides can see a duplicate in either, and none is left.
pub(super) fn turn(peer: SocketAddr) -> Duration {
    Duration::from_secs(if peer.ip().to_canonical().is_ipv6() { 2 } else { 0 })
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

pub(super) async fn tracker(text: &str) -> Option<(url::Url, SocketAddr)> {
    let url = url::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "udp") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let port = url.port_or_known_default()?;
    let addrs: Vec<_> = match url.host()? {
        url::Host::Ipv4(ip) => vec![(ip, port).into()],
        url::Host::Ipv6(ip) => vec![(ip, port).into()],
        url::Host::Domain(name) => {
            timeout(Duration::from_secs(3), tokio::net::lookup_host((name, port))).await.ok()?.ok()?.collect()
        }
    };
    let addr = addrs.into_iter().find(|a| public(*a))?;
    Some((url, addr))
}

/// Looks up only addresses on the internet, also when the name of a tracker gets another one later.
struct Public;

impl reqwest::dns::Resolve for Public {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 1)).await?;
            let found: Vec<_> = found.filter(|a| public(*a)).map(|a| SocketAddr::new(a.ip(), 0)).collect();
            Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A client for trackers that stays in use.
pub(super) fn http() -> Result<reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    let build = || {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(Public))
            .user_agent(concat!("Nova/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(err)
    };
    CLIENT.get_or_init(build).clone()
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
    port: u16,
    left: u64,
) -> Option<Vec<SocketAddr>> {
    let escape = |b: [u8; 20]| b.iter().map(|v| format!("%{v:02X}")).collect::<String>();
    let original = url.query().map(|q| format!("&{q}")).unwrap_or_default();
    url.set_query(Some(&format!("info_hash={}&peer_id={}&port={port}&uploaded=0&downloaded=0&left={left}&compact=1&numwant=40&event=started{original}",escape(hash),escape(id))));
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
async fn discover(base: &Path, swarm: &Swarm, id: [u8; 20], limits: &Arc<Limits>) -> Result<Vec<Peer>, String> {
    // Where the seeder listens, which may have the torrent later.
    let port = super::port(base)?;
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
        let rx = stream::once(http_peers(client.clone(), url, hash.0, id, port, swarm.total))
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
                port,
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
        .map(|addr| async move {
            tokio::time::sleep(turn(addr)).await;
            timeout(Duration::from_secs(5), Peer::connect(addr, swarm, &id, limits.clone())).await
        })
        .buffer_unordered(DIALS);
    tokio::pin!(incoming);
    let mut peers = vec![];
    let until = tokio::time::Instant::now() + Duration::from_secs(12);
    while peers.len() < MAX_PEERS {
        let wait =
            if peers.is_empty() { until } else { until.min(tokio::time::Instant::now() + Duration::from_millis(250)) };
        let Ok(Some(result)) = tokio::time::timeout_at(wait, incoming.next()).await else { break };
        if let Ok(Ok(peer)) = result {
            // One that has several addresses would close the other connections.
            if peers.iter().all(|p: &Peer| p.id != peer.id) {
                peers.push(peer);
            }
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

type Batch = Vec<(u64, Block)>;
type Piece = (u64, Vec<u8>);

pub(crate) struct Client {
    cancel: crate::DownloadCancel,
    base: PathBuf,
    /// Peers that have nothing to do.
    peers: Vec<Peer>,
    /// Peers that get some pieces. One that fails does not come back.
    busy: FuturesUnordered<BoxFuture<'static, (Result<Peer, String>, Batch)>>,
    /// Pieces on their way, with their size and when they were asked for.
    flying: HashMap<u64, (u64, Instant)>,
    arrived: (UnboundedSender<Piece>, UnboundedReceiver<Piece>),
    /// Pieces to get before they are asked for, in this order.
    plan: VecDeque<(u64, Block)>,
    ready: HashMap<u64, Vec<u8>>,
    found: Instant,
    swarm: Swarm,
    /// Connections were lost, so peers may be there again.
    lost: bool,
    retries: u32,
    total: u64,
    unit: u64,
    v2: bool,
    // The last field, as the others use it until they are dropped.
    rt: Arc<tokio::runtime::Runtime>,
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
        let peers = rt.block_on(enabled(base, &cancel, discover(base, &swarm, super::peer_id(), &Limits::of(base))))?;
        Ok(Self {
            cancel,
            base: base.into(),
            peers,
            busy: FuturesUnordered::new(),
            flying: HashMap::new(),
            arrived: unbounded_channel(),
            plan: VecDeque::new(),
            ready: HashMap::new(),
            found: Instant::now(),
            total: swarm.total,
            unit: swarm.unit,
            swarm,
            lost: false,
            retries: 0,
            v2,
            rt: Arc::new(rt),
        })
    }
}
impl Client {
    /// Get these pieces next, as far ahead as memory allows. Others are forgotten.
    pub fn expect(&mut self, pieces: impl Iterator<Item = (u64, Block)>) {
        let mut all = HashSet::new();
        self.plan = pieces
            .filter(|(i, block)| {
                let known = self.ready.contains_key(i) || self.flying.contains_key(i);
                all.insert(*i) && !known && self.check(*i, block).is_ok()
            })
            .collect();
        // What nobody wants any more would take up the memory.
        self.ready.retain(|i, _| all.contains(i));
    }

    /// Whether a piece is on its way with enough others after it.
    pub fn expects(&self, ordinal: u64, more: usize) -> bool {
        self.plan.len() >= more && (self.ready.contains_key(&ordinal) || self.flying.contains_key(&ordinal))
    }

    /// Whether to look for peers again. A swarm without any is not asked all the time.
    pub fn is_spent(&self) -> bool {
        use crate::bridges::Provider;
        self.exhausted() && self.found.elapsed() > Duration::from_secs(60)
    }

    fn check(&self, ordinal: u64, block: &Block) -> Result<u32, String> {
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
        Ok(index)
    }

    /// Give a peer some pieces to get.
    fn ask(&mut self, peer: usize, batch: Batch) {
        let mut peer = self.peers.swap_remove(peer);
        let begun = Instant::now();
        self.flying.extend(batch.iter().map(|(i, block)| (*i, (block.size, begun))));
        let done = self.arrived.0.clone();
        self.busy.push(Box::pin(async move {
            if let Err(e) = peer.pieces(&batch, &done).await {
                return (Err(e), batch);
            }
            if begun.elapsed() < QUICK {
                peer.batch = (peer.batch * 2).min(LARGE);
            } else if begun.elapsed() > QUICK * 3 {
                peer.batch = (peer.batch / 2).max(BATCH);
            }
            (Ok(peer), batch)
        }));
    }

    /// Give all idle peers something from the plan. The piece that is needed now has room in any case.
    fn assign(&mut self, needed: u64) {
        let flying = self.flying.values().map(|(size, _)| *size);
        let mut ahead = self.ready.values().map(|d| d.len() as u64).chain(flying).sum::<u64>();
        for peer in (0..self.peers.len()).rev() {
            let most = self.peers[peer].batch;
            let (mut batch, mut size, mut skipped) = (vec![], 0, 0);
            while let Some((i, block)) = self.plan.get(skipped) {
                let full = ahead + block.size > AHEAD && *i != needed;
                if size > 0 && size + block.size > most || full || skipped > 64 {
                    break;
                }
                if self.peers[peer].has(*i as u32) {
                    (size, ahead) = (size + block.size, ahead + block.size);
                    batch.extend(self.plan.remove(skipped));
                } else {
                    skipped += 1;
                }
            }
            if !batch.is_empty() {
                self.ask(peer, batch);
            }
        }
    }

    fn keep(&mut self, (ordinal, data): Piece) {
        // It can arrive twice.
        self.retries = 0;
        if self.flying.remove(&ordinal).is_some() {
            self.ready.insert(ordinal, data);
        }
    }

    async fn get(&mut self, ordinal: u64, block: &Block) -> Result<Vec<u8>, String> {
        loop {
            while let Ok(piece) = self.arrived.1.try_recv() {
                self.keep(piece);
            }
            if let Some(data) = self.ready.remove(&ordinal) {
                return Ok(data);
            }
            match self.flying.get(&ordinal) {
                // It goes out together with those after it.
                None if self.plan.front().is_none_or(|(i, _)| *i != ordinal) => {
                    self.plan.retain(|(i, _)| *i != ordinal);
                    self.plan.push_front((ordinal, block.clone()));
                }
                Some((_, begun)) if begun.elapsed() > LATE => {
                    if let Some(peer) = self.peers.iter().position(|p| p.has(ordinal as u32)) {
                        self.ask(peer, vec![(ordinal, block.clone())]);
                    }
                }
                _ => (),
            }
            self.assign(ordinal);
            if self.busy.is_empty() {
                self.plan.retain(|(i, _)| *i != ordinal);
                if self.lost && self.retries < RETRIES {
                    tokio::time::sleep(Duration::from_secs(1 << self.retries)).await;
                    self.retries += 1;
                    let id = super::peer_id();
                    self.peers =
                        discover(&self.base, &self.swarm, id, &Limits::of(&self.base)).await.unwrap_or_default();
                    self.found = Instant::now();
                    continue;
                }
                return Err("No verified copy of this piece on Nova or sampled swarm peers".into());
            }
            tokio::select! {
                Some(piece) = self.arrived.1.recv() => self.keep(piece),
                Some((peer, batch)) = self.busy.next() => {
                    while let Ok(piece) = self.arrived.1.try_recv() {
                        self.keep(piece);
                    }
                    if let Err(e) = &peer {
                        self.lost |= e != DAMAGED;
                        // Others may have what it still owes.
                        for piece in batch.into_iter().rev() {
                            if self.flying.remove(&piece.0).is_some() && piece.0 != ordinal {
                                self.plan.push_front(piece);
                            }
                        }
                    }
                    self.peers.extend(peer);
                }
                _ = tokio::time::sleep(LATE) => (),
            }
        }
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
        self.peers.is_empty() && self.busy.is_empty()
    }
    fn fetch(&mut self, ordinal: u64, block: &Block) -> Result<Vec<u8>, String> {
        self.check(ordinal, block)?;
        let (base, cancel, rt) = (self.base.clone(), self.cancel.clone(), self.rt.clone());
        // It has one thread, so peers only go on while someone waits for a piece.
        rt.block_on(enabled(&base, &cancel, self.get(ordinal, block)))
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
    let good = ["udp://1.1.1.1:6969/announce", "http://[2606:4700:4700::1111]:80/announce"];
    list.extend(good.map(String::from));
    assert_eq!(public_trackers(&list).await, [good[0], "http://[2606:4700:4700::1111]/announce"]);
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
            http_peers(reqwest::Client::builder().no_proxy().build().unwrap(), url, [255; 20], [1; 20], 1, 123).await;
        server.await.unwrap();
        if oversized {
            assert!(answer.is_none());
        } else {
            assert_eq!(answer.unwrap(), ["127.0.0.1:6881".parse::<SocketAddr>().unwrap()]);
        }
    }
}
