#[cfg(test)]
use super::tracker::http_peers;
use super::tracker::{Announce, Session};
use super::{activity, pieces::Swarm};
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
use librqbit::dht::Id20;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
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
pub(super) const UNAVAILABLE: &str = "No verified copy of this piece on Nova or sampled swarm peers";
const DAMAGED: &str = "Damaged piece";
/// How often to look for peers again after all connections were lost.
const RETRIES: u32 = 4;
/// How often one transfer looks for more peers because those it has hold only part of the torrent.
const LOOKS: u32 = 5;
/// When another peer is asked for the piece that is needed next.
const LATE: Duration = Duration::from_secs(4);
/// Data that may be ahead of the piece that is needed next.
const AHEAD: u64 = 64 * 1024 * 1024;
const MAX_PEERS: usize = 8;
/// Most addresses in a swarm do not answer, so many are tried at the same time.
const CANDIDATES: usize = 96;
const DIALS: usize = 24;
/// How long the other tracker names get after the first one is found.
const GRACE: Duration = Duration::from_secs(1);
const INTERESTED: &[u8] = &[0, 0, 0, 1, 2];

pub(super) async fn connect(route: &crate::ConnectionSettings, addr: SocketAddr) -> Result<TcpStream, String> {
    route.dial(&addr.ip().to_string(), addr.port(), false).await.map_err(err)
}

pub(super) trait PeerStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> PeerStream for T {}
type Stream = (Box<dyn PeerStream>, Option<Arc<librqbit_utp::UtpSocketUdp>>);

pub(super) async fn dial(policy: &crate::TorrentSettings, addr: SocketAddr) -> Result<Stream, String> {
    if policy.protocol != crate::PeerProtocol::Utp {
        let result =
            timeout(Duration::from_secs(3), connect(&policy.connection, addr)).await.map_err(err).and_then(|r| r);
        match result {
            Ok(tcp) => {
                tcp.set_nodelay(true).map_err(err)?;
                return Ok((Box::new(tcp), None));
            }
            Err(e) if policy.protocol == crate::PeerProtocol::Tcp || policy.proxied() => return Err(e),
            Err(_) => {}
        }
    }
    let binding = super::discovery::Binding::new(&policy.connection, Some(addr.is_ipv4()))?;
    let socket = binding.utp(0, Default::default()).await?;
    let stream = socket.connect(addr).await.map_err(err)?;
    Ok((Box::new(stream), Some(socket)))
}

struct Peer {
    stats: Arc<activity::ConnectionStats>,
    tcp: Box<dyn PeerStream>,
    _utp: Option<Arc<librqbit_utp::UtpSocketUdp>>,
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
    async fn connect(
        policy: &crate::TorrentSettings,
        addr: SocketAddr,
        swarm: &Swarm,
        id: &[u8; 20],
        limits: Arc<Limits>,
    ) -> Result<Self, String> {
        let opening = async {
            let stream = dial(policy, addr).await?;
            Self::handshake(stream, addr, swarm, id, limits, false).await
        };
        timeout(Duration::from_secs(6), opening).await.map_err(err)??.unchoke().await
    }
    async fn unchoke(mut self) -> Result<Self, String> {
        for _ in 0..64 {
            let msg = self.message().await?;
            if self.control(&msg)? && self.unchoked {
                return Ok(self);
            }
        }
        Err("Peer did not unchoke".into())
    }
    async fn handshake(
        (mut tcp, utp): Stream,
        addr: SocketAddr,
        swarm: &Swarm,
        id: &[u8; 20],
        limits: Arc<Limits>,
        inbound: bool,
    ) -> Result<Self, String> {
        let mut hello = [0u8; 68];
        hello[..20].copy_from_slice(HELLO);
        // BEP 52 truncates the routing hash only.
        hello[28..48].copy_from_slice(&swarm.infohash[..20]);
        hello[48..].copy_from_slice(id);
        if !inbound {
            tcp.write_all(&hello).await.map_err(err)?;
        }
        let mut reply = [0; 68];
        tcp.read_exact(&mut reply).await.map_err(err)?;
        if hello[..20] != reply[..20] || hello[28..48] != reply[28..48] || reply[48..] == hello[48..] {
            return Err("Wrong swarm".into());
        }
        if inbound {
            tcp.write_all(&hello).await.map_err(err)?;
        }
        tcp.write_all(INTERESTED).await.map_err(err)?;
        Ok(Self {
            stats: activity::ConnectionStats::new(addr),
            tcp,
            _utp: utp,
            id: reply[48..].try_into().map_err(err)?,
            bits: None,
            unchoked: false,
            limits,
            batch: BATCH,
        })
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
    async fn pieces(
        &mut self,
        wanted: &[(u64, Block)],
        done: &UnboundedSender<Piece>,
        downloaded: &AtomicU64,
    ) -> Result<(), String> {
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
            // Track payload actually transferred, including unfinished pieces on cancellation.
            downloaded.fetch_add((end - offset) as u64, Relaxed);
            data[offset..end].copy_from_slice(&msg[9..]);
            self.stats.bytes.add(end - offset);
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
        IpAddr::V6(ip) => {
            // Exclude protocol assignments, documentation and 6to4, without
            // dropping globally routed networks in 2001::/16.
            let [first, second, ..] = ip.segments();
            (0x2000..0x4000).contains(&first)
                && first != 0x2002
                && !(first == 0x2001 && (second < 0x200 || second == 0xdb8))
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

async fn tracker(text: &str, route: &crate::ConnectionSettings) -> Option<(url::Url, Vec<SocketAddr>)> {
    if route.proxy.is_some() {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "udp") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let port = url.port_or_known_default()?;
    let addrs: Vec<_> = match url.host()? {
        url::Host::Ipv4(ip) => vec![(ip, port).into()],
        url::Host::Ipv6(ip) => vec![(ip, port).into()],
        url::Host::Domain(name) => timeout(Duration::from_secs(3), route.lookup(name, port)).await.ok()?.ok()?,
    };
    Some((url, addrs))
}

// Keep both address families for UDP. Choosing just the first DNS result
// strands an IPv4-only client when the tracker also has an AAAA record.
fn endpoints(url: url::Url, addrs: Vec<SocketAddr>, policy: &crate::TorrentSettings) -> Vec<(url::Url, SocketAddr)> {
    let allowed = |a: &SocketAddr| public(*a) && !(policy.filter_trackers && policy.blocked(*a));
    if url.scheme() != "udp" {
        // The managed HTTPS client resolves this name again for TLS.
        return if addrs.iter().all(allowed) {
            addrs.into_iter().take(1).map(|a| (url.clone(), a)).collect()
        } else {
            vec![]
        };
    }
    let mut seen = [false; 2];
    addrs
        .into_iter()
        .filter(allowed)
        .filter_map(|addr| {
            if std::mem::replace(&mut seen[usize::from(addr.is_ipv6())], true) {
                return None;
            }
            let mut pinned = url.clone();
            pinned.set_ip_host(addr.ip()).ok()?;
            Some((pinned, addr))
        })
        .collect()
}

/// What these lookups find, in their order. Many torrents name a tracker whose name servers are gone, and a transfer
/// starts only after this, so once one lookup has succeeded the others get `GRACE` instead of their whole time.
async fn prompt<T>(lookups: impl Iterator<Item = impl std::future::Future<Output = Option<T>>>) -> Vec<T> {
    let mut waiting: FuturesUnordered<_> =
        lookups.enumerate().map(|(i, lookup)| async move { (i, lookup.await) }).collect();
    let mut found = std::collections::BTreeMap::new();
    let mut until = None;
    loop {
        let next = match until {
            Some(until) => tokio::time::timeout_at(until, waiting.next()).await.unwrap_or(None),
            None => waiting.next().await,
        };
        let Some((i, answer)) = next else { return found.into_values().collect() };
        if let Some(answer) = answer {
            found.insert(i, answer);
            until.get_or_insert_with(|| tokio::time::Instant::now() + GRACE);
        }
    }
}

pub(super) async fn resolved(trackers: &[String], policy: &crate::TorrentSettings) -> Vec<(url::Url, SocketAddr)> {
    let mut seen = HashSet::new();
    prompt(trackers.iter().take(64).map(|t| tracker(t, &policy.connection)))
        .await
        .into_iter()
        .flat_map(|(u, addrs)| endpoints(u, addrs, policy))
        .filter(|(u, _)| seen.insert(u.clone()))
        .collect()
}

pub(super) async fn public_trackers(trackers: &[String], policy: &crate::TorrentSettings) -> Vec<String> {
    resolved(trackers, policy).await.into_iter().map(|(u, _)| u.to_string()).collect()
}

pub(crate) fn proxy_tracker(text: &str) -> Option<url::Url> {
    let url = url::Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let port = url.port_or_known_default()?;
    let allowed = match url.host()? {
        url::Host::Ipv4(ip) => public((ip, port).into()),
        url::Host::Ipv6(ip) => public((ip, port).into()),
        url::Host::Domain(host) => {
            let host = host.trim_end_matches('.');
            port != 0 && host.contains('.') && !host.ends_with(".localhost") && !host.ends_with(".local")
        }
    };
    allowed.then_some(url)
}

#[cfg(test)]
thread_local! { pub(crate) static TEST_PEER: std::cell::Cell<Option<SocketAddr>> = const {std::cell::Cell::new(None)}; }
type Incoming = futures::stream::BoxStream<'static, Peer>;

/// Bound downloads have their own listener, just like the managed client.
/// Never give an incoming peer the hash until it has supplied the right one.
async fn listen(
    policy: &crate::TorrentSettings,
    swarm: &Swarm,
    id: [u8; 20],
    port: u16,
    limits: Arc<Limits>,
) -> Result<(u16, Incoming), String> {
    use crate::PeerProtocol;
    let binding = super::discovery::Binding::new(&policy.connection, None)?;
    let listener = binding.listen(port)?;
    let port = listener.bind_addr().port();
    let mut listeners: Vec<futures::stream::BoxStream<'static, (SocketAddr, Stream)>> = vec![];
    if policy.protocol != PeerProtocol::Utp {
        listeners.push(
            stream::unfold(listener, |listener| async move {
                let (tcp, addr) = listener.accept().await.ok()?;
                Some(((addr, (Box::new(tcp) as Box<dyn PeerStream>, None)), listener))
            })
            .boxed(),
        );
    }
    if policy.protocol != PeerProtocol::Tcp {
        match binding.utp(port, Default::default()).await {
            Ok(utp) => listeners.push(
                stream::unfold(utp, |utp| async move {
                    let stream = utp.accept().await.ok()?;
                    Some(((stream.remote_addr(), (Box::new(stream) as Box<dyn PeerStream>, Some(utp.clone()))), utp))
                })
                .boxed(),
            ),
            Err(e) if listeners.is_empty() => return Err(e),
            Err(_) => {}
        }
    }
    let max_peers = peer_limit(policy).min(DIALS);
    let policy = policy.clone();
    let swarm = Arc::new(swarm.clone());
    let peers = stream::select_all(listeners)
        .filter(move |(addr, _)| futures::future::ready(!policy.blocked(*addr)))
        .map(move |(addr, stream)| {
            let (limits, swarm) = (limits.clone(), swarm.clone());
            async move {
                let work = async { Peer::handshake(stream, addr, &swarm, &id, limits, true).await?.unchoke().await };
                timeout(STALL, work).await.ok()?.ok()
            }
        })
        .buffer_unordered(max_peers)
        .filter_map(futures::future::ready);
    Ok((port, peers.boxed()))
}

struct Network {
    ask: Announce,
    trackers: Session,
    incoming: Option<Incoming>,
    downloaded: Arc<AtomicU64>,
    payload: Option<u64>,
}

impl Network {
    async fn open(
        base: &Path,
        policy: &crate::TorrentSettings,
        swarm: &Swarm,
        payload: Option<u64>,
    ) -> Result<Self, String> {
        let id = policy.peer_id();
        let port = super::port(base)?;
        let (port, incoming) = if policy.connection.bound() && !policy.proxied() {
            let (port, rx) = listen(policy, swarm, id, port + 1, Limits::of(base)).await?;
            (port, Some(rx))
        } else {
            (port, None)
        };
        let left = if let Some(size) = payload {
            size.saturating_sub(super::ledger::seed_size(base, &swarm.infohash)?)
        } else {
            swarm.total
        };
        let ask =
            Announce { hash: swarm.infohash[..20].try_into().map_err(err)?, id, port, left, ..Default::default() };
        Ok(Self { ask, trackers: Session::default(), incoming, downloaded: Default::default(), payload })
    }

    fn progress(&self, received: u64) -> Announce {
        // Receiving a boundary piece or the same piece twice need not
        // complete a file. Reserve zero for a verified, saved torrent.
        let left = self.ask.left.saturating_sub(received).max(self.ask.left.min(1));
        Announce { downloaded: self.downloaded.load(Relaxed), left, ..self.ask }
    }
}

fn peer_limit(policy: &crate::TorrentSettings) -> usize {
    super::options::cap(policy.connections_per_torrent).min(super::options::cap(policy.max_connections))
}

async fn discover(
    network: &mut Network,
    policy: &crate::TorrentSettings,
    swarm: &Swarm,
    received: u64,
    limits: &Arc<Limits>,
    initial: Vec<SocketAddr>,
    status: &mut super::discovery::Sources,
) -> Result<Vec<Peer>, String> {
    let ask = network.progress(received);
    let id = ask.id;
    #[cfg(test)]
    if let Some(addr) = TEST_PEER.get() {
        return Ok(vec![timeout(Duration::from_secs(4), Peer::connect(policy, addr, swarm, &id, limits.clone()))
            .await
            .map_err(err)??]);
    }
    let hash = Id20::new(ask.hash);
    let mut sources: Vec<futures::stream::BoxStream<'_, SocketAddr>> = vec![];
    let mut active_dht = None;
    let mut _dht_guard = None;
    *status = Default::default();
    if !initial.is_empty() && !swarm.private {
        sources.push(stream::iter(initial).boxed());
    }
    let trackers = network.trackers.announce(policy, &swarm.trackers, swarm.private, ask);
    if policy.proxied() && sources.is_empty() {
        let (peers, _) = trackers.await?;
        sources.push(stream::iter(peers).boxed());
    } else {
        sources.push(stream::once(async { trackers.await.unwrap_or_default().0 }).flat_map(stream::iter).boxed());
    }
    if !policy.proxied() && policy.dht && !swarm.private {
        if let Ok(dht) = super::discovery::dht(&policy.connection).await {
            _dht_guard = Some(dht.cancellation_token().clone().drop_guard());
            let announce = network.incoming.is_some().then_some(ask.port);
            sources.push(dht.get_peers(hash, announce).boxed());
            active_dht = Some(dht);
        }
    }
    let mut seen = std::collections::HashSet::new();
    let limit = peer_limit(policy);
    let incoming = stream::select_all(sources)
        .filter_map(|addr| {
            futures::future::ready((public(addr) && !policy.blocked(addr) && seen.insert(addr)).then_some(addr))
        })
        .take(CANDIDATES)
        .map(|addr| async move {
            tokio::time::sleep(turn(addr)).await;
            timeout(STALL, Peer::connect(policy, addr, swarm, &id, limits.clone())).await
        })
        .buffer_unordered(DIALS.min(limit));
    let outgoing = incoming.filter_map(|r| futures::future::ready(r.ok().and_then(Result::ok))).boxed();
    let mut incoming: futures::stream::BoxStream<'_, Peer> = match network.incoming.as_mut() {
        Some(listening) => stream::select(outgoing, listening).boxed(),
        None => outgoing,
    };
    let mut peers = vec![];
    let until = tokio::time::Instant::now() + Duration::from_secs(if active_dht.is_some() { 30 } else { 18 });
    while peers.len() < MAX_PEERS.min(limit) {
        let wait =
            if peers.is_empty() { until } else { until.min(tokio::time::Instant::now() + Duration::from_millis(250)) };
        let Ok(Some(peer)) = tokio::time::timeout_at(wait, incoming.next()).await else { break };
        // A peer with several addresses would close the other connections.
        if peers.iter().all(|p: &Peer| p.id != peer.id) {
            peers.push(peer);
        }
    }
    drop(incoming);
    status.tracker_endpoints = network.trackers.count;
    status.seen = seen.len();
    status.dht_nodes = active_dht.as_ref().map(super::discovery::nodes);
    Ok(peers)
}

pub(super) async fn enabled<T>(
    base: &Path,
    route: &crate::ConnectionSettings,
    cancel: &crate::DownloadCancel,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::pin!(work);
    while extensions::is_enabled(base, BITTORRENT) {
        if &activity::settings(base)?.connection != route {
            return Err("Connection settings changed. Retry the download.".into());
        }
        route.binding(None).map_err(err)?;
        tokio::select! {
            _=cancel.cancelled()=>return Err(crate::DOWNLOAD_CANCELLED.into()),
            value=&mut work=>return value,
            _=tokio::time::sleep(Duration::from_millis(250))=>{}
        }
    }
    Err("BitTorrent is disabled".into())
}

type Batch = Vec<(u64, Block)>;
type Pending = BoxFuture<'static, ([u8; 20], Result<Peer, String>, Batch)>;
type Piece = (u64, Vec<u8>);

pub(crate) struct Client {
    cancel: crate::DownloadCancel,
    base: PathBuf,
    policy: crate::TorrentSettings,
    connected: HashMap<[u8; 20], Arc<activity::ConnectionStats>>,
    received: u64,
    network: Network,
    discovery: super::discovery::Sources,
    begun: Instant,
    reported: Option<Instant>,
    /// Peers that have nothing to do.
    peers: Vec<Peer>,
    /// Peers that get some pieces. One that fails does not come back.
    busy: FuturesUnordered<Pending>,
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
    looks: u32,
    total: u64,
    unit: u64,
    v2: bool,
    // The last field, as the others use it until they are dropped.
    rt: Arc<tokio::runtime::Runtime>,
}
impl Client {
    pub fn new(base: &Path, swarm: Swarm) -> Result<Self, String> {
        Self::cancellable(base, swarm, crate::DownloadCancel::new(), vec![])
    }
    pub fn cancellable(
        base: &Path,
        swarm: Swarm,
        cancel: crate::DownloadCancel,
        initial: Vec<SocketAddr>,
    ) -> Result<Self, String> {
        Self::open(base, swarm, cancel, initial, None)
    }
    pub(super) fn open(
        base: &Path,
        swarm: Swarm,
        cancel: crate::DownloadCancel,
        initial: Vec<SocketAddr>,
        payload: Option<u64>,
    ) -> Result<Self, String> {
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
        let policy = activity::settings(base)?;
        let mut swarm = swarm;
        swarm.trackers = policy.trackers_for(swarm.trackers, swarm.private);
        let network = rt.block_on(Network::open(base, &policy, &swarm, payload))?;
        let mut client = Self {
            cancel,
            base: base.into(),
            policy,
            connected: HashMap::new(),
            discovery: Default::default(),
            received: 0,
            network,
            begun: Instant::now(),
            reported: None,
            peers: vec![],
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
            looks: 0,
            v2,
            rt: Arc::new(rt),
        };
        client.peers = client.rt.block_on(enabled(
            base,
            &client.policy.connection,
            &client.cancel,
            discover(
                &mut client.network,
                &client.policy,
                &client.swarm,
                0,
                &Limits::of(base),
                initial,
                &mut client.discovery,
            ),
        ))?;
        client.connected = client.peers.iter().map(|p| (p.id, p.stats.clone())).collect();
        client.found = Instant::now();
        client.begun = client.found;
        Ok(client)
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
        let downloaded = self.network.downloaded.clone();
        self.busy.push(Box::pin(async move {
            if let Err(e) = peer.pieces(&batch, &done, &downloaded).await {
                return (peer.id, Err(e), batch);
            }
            if begun.elapsed() < QUICK {
                peer.batch = (peer.batch * 2).min(LARGE);
            } else if begun.elapsed() > QUICK * 3 {
                peer.batch = (peer.batch / 2).max(BATCH);
            }
            (peer.id, Ok(peer), batch)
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
        if self.network.trackers.next.is_some_and(|at| at <= Instant::now()) {
            let ask = self.network.progress(self.received);
            self.network.trackers.next = Some(Instant::now() + Duration::from_secs(60));
            let _ = timeout(
                Duration::from_secs(3),
                self.network.trackers.announce(&self.policy, &self.swarm.trackers, self.swarm.private, ask),
            )
            .await;
        }
        loop {
            self.report(ordinal * self.unit);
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
                // The first peers to answer may hold only part of it. Look on, unless nobody had anything.
                let partial = !self.lost && self.received > 0 && self.looks < LOOKS;
                self.looks += u32::from(partial);
                if partial || self.lost && self.retries < RETRIES {
                    // A peer would close a second connection from here.
                    self.peers.clear();
                    tokio::time::sleep(Duration::from_secs(1 << self.retries)).await;
                    self.retries += 1;
                    self.peers = discover(
                        &mut self.network,
                        &self.policy,
                        &self.swarm,
                        self.received,
                        &Limits::of(&self.base),
                        vec![],
                        &mut self.discovery,
                    )
                    .await
                    .unwrap_or_default();
                    self.connected = self.peers.iter().map(|p| (p.id, p.stats.clone())).collect();
                    self.found = Instant::now();
                    continue;
                }
                return Err(UNAVAILABLE.into());
            }
            tokio::select! {
                Some(peer) = async {self.network.incoming.as_mut()?.next().await},
                    if self.network.incoming.is_some() && self.connected.len()<MAX_PEERS.min(peer_limit(&self.policy)) => {
                    if let std::collections::hash_map::Entry::Vacant(entry)=self.connected.entry(peer.id){
                        entry.insert(peer.stats.clone());
                        self.peers.push(peer);
                    }
                }
                Some(piece) = self.arrived.1.recv() => self.keep(piece),
                Some((id,peer, batch)) = self.busy.next() => {
                    while let Ok(piece) = self.arrived.1.try_recv() {
                        self.keep(piece);
                    }
                    if let Err(e) = &peer {
                        self.connected.remove(&id);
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
                _ = tokio::time::sleep(Duration::from_secs(1)) => (),
            }
        }
    }
}
impl Client {
    fn report(&mut self, position: u64) {
        if self.reported.is_some_and(|last| last.elapsed() < Duration::from_secs(1)) {
            return;
        }
        let rate = (self.received as f64 / self.begun.elapsed().as_secs_f64()) as u64;
        let eta = (rate > 0).then(|| (self.total - position).div_ceil(rate));
        activity::download(
            &self.base,
            &self.swarm.infohash,
            Some(activity::Live {
                eta,
                discovery: Some(self.discovery.clone()),
                ..activity::Live::connections(&self.connected, false)
            }),
            0,
        );
        self.reported = Some(Instant::now());
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.network.trackers.started()
            && extensions::is_enabled(&self.base, BITTORRENT)
            && activity::settings(&self.base).is_ok_and(|s| s.connection == self.policy.connection)
            && tokio::runtime::Handle::try_current().is_err()
        {
            self.peers.clear();
            self.busy.clear();
            let mut ask = self.network.progress(self.received);
            if let Some(size) = self.network.payload {
                if let Ok(held) = super::ledger::seed_size(&self.base, &self.swarm.infohash) {
                    ask.left = size.saturating_sub(held);
                }
            }
            let complete = self.network.ask.left > 0 && ask.left == 0 && self.received > 0;
            self.rt.block_on(self.network.trackers.finish(&self.policy, ask, complete));
        }
        if self.reported.is_some() {
            activity::download(&self.base, &self.swarm.infohash, None, 0);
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
        let route = self.policy.connection.clone();
        let result = rt.block_on(enabled(&base, &route, &cancel, self.get(ordinal, block)));
        if let Ok(bytes) = &result {
            self.received += bytes.len() as u64;
        }
        result
    }
}

#[test]
fn automatic_discovery_excludes_private_targets() {
    for addr in [
        "127.0.0.1:1234",
        "[::1]:80",
        "[::ffff:127.0.0.1]:1234",
        "[fe80::1]:80",
        "[2001:db8::1]:80",
        "[2002:101:101::1]:80",
        "192.168.1.1:80",
        "169.254.169.254:80",
        "10.0.0.1:1",
        "1.1.1.1:0",
    ] {
        assert!(!public(addr.parse().unwrap()));
    }
}

#[test]
fn udp_tracker_keeps_both_routable_address_families_without_duplicate_announces() {
    let url = url::Url::parse("udp://tracker.example:80/announce").unwrap();
    let addresses = ["[2001:4860::1]:80", "127.0.0.1:80", "1.1.1.1:80", "1.1.1.1:80", "[2606:4700::1]:80"]
        .map(|s| s.parse().unwrap());
    let found = endpoints(url, addresses.to_vec(), &Default::default());
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].1, addresses[0]);
    assert_eq!(found[1].1, addresses[2]);
}

#[test]
fn looks_for_other_peers_when_the_first_hold_only_part() {
    use crate::bridges::Provider;
    use sha1::{Digest, Sha1};
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    TEST_PEER.set(Some(listener.local_addr().unwrap()));
    // The first connection has the first piece, the next has both.
    let server = std::thread::spawn(move || {
        for (id, held) in [(1u8, 0x80u8), (2, 0xc0)] {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut hello = [0; 68];
            tcp.read_exact(&mut hello).unwrap();
            hello[20..28].fill(0);
            hello[48..].fill(id);
            tcp.write_all(&hello).unwrap();
            tcp.write_all(&[0, 0, 0, 2, 5, held, 0, 0, 0, 1, 1]).unwrap();
            let mut size = [0; 4];
            while tcp.read_exact(&mut size).is_ok() {
                let mut msg = vec![0; u32::from_be_bytes(size) as usize];
                tcp.read_exact(&mut msg).unwrap();
                if msg.first() == Some(&6) {
                    tcp.write_all(&(9 + REQUEST as u32).to_be_bytes()).unwrap();
                    tcp.write_all(&[7]).unwrap();
                    tcp.write_all(&msg[1..9]).unwrap();
                    tcp.write_all(&[msg[4]; REQUEST]).unwrap();
                }
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let node = crate::Nova::open(dir.path()).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    let swarm = Swarm {
        infohash: vec![9; 20].into(),
        trackers: vec![],
        private: false,
        unit: REQUEST as u64,
        total: 2 * REQUEST as u64,
    };
    let mut client = Client::new(dir.path(), swarm).unwrap();
    for piece in [0u8, 1] {
        let data = vec![piece; REQUEST];
        let block =
            Block { algorithm: "sha1".into(), digest: Sha1::digest(&data).to_vec().into(), size: data.len() as u64 };
        assert_eq!(client.fetch(piece.into(), &block).unwrap(), data);
    }
    drop(client);
    TEST_PEER.set(None);
    server.join().unwrap();
}

#[tokio::test(start_paused = true)]
async fn dead_tracker_names_do_not_hold_up_the_others() {
    let look = |wait, answer: Option<u8>| async move {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        answer
    };
    let started = tokio::time::Instant::now();
    // Failed at once, dead, slow but in time, first to answer.
    let found = prompt([look(10, None), look(3000, None), look(900, Some(2)), look(50, Some(3))].into_iter()).await;
    assert_eq!(found, [2, 3]);
    assert_eq!(started.elapsed().as_millis(), 1050);
    // The only good one is waited for.
    assert_eq!(prompt([look(10, None), look(2900, Some(1))].into_iter()).await, [1]);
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
    assert_eq!(public_trackers(&list, &Default::default()).await, [good[0], "http://[2606:4700:4700::1111]/announce"]);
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
        let answer = http_peers(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            url,
            Announce { hash: [255; 20], id: [1; 20], port: 1, left: 123, ..Default::default() },
        )
        .await;
        server.await.unwrap();
        if oversized {
            assert!(answer.is_none());
        } else {
            assert_eq!(answer.unwrap().0, ["127.0.0.1:6881".parse::<SocketAddr>().unwrap()]);
        }
    }
}

#[tokio::test]
async fn socks5_forwards_tracker_names_and_peer_addresses_without_direct_fallback() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut policy = crate::TorrentSettings::default();
    policy.connection.proxy = Some(listener.local_addr().unwrap().to_string());
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = trap.local_addr().unwrap();
    let server = tokio::spawn(test_proxy(listener, local, None));
    let trackers = ["udp://unused.invalid:80", "http://127.0.0.1/test", "http://tracker.invalid/a"].map(String::from);
    let ask = Announce { hash: [7; 20], id: [8; 20], port: 1234, left: 0, uploaded: 45, ..Default::default() };
    let (peers, interval) = Session::default().announce(&policy, &trackers, false, ask).await.unwrap();
    assert_eq!(peers, ["1.1.1.1:6881".parse::<SocketAddr>().unwrap()]);
    assert_eq!(interval, Duration::from_secs(120));
    let mut tcp = connect(&policy.connection, local).await.unwrap();
    assert_eq!(tcp.read_u16().await.unwrap(), u16::from_be_bytes(*b"ok"));
    server.await.unwrap();
    assert!(connect(&policy.connection, local).await.is_err());
    assert!(timeout(Duration::from_millis(100), trap.accept()).await.is_err());
    assert!(Session::default().announce(&policy, &trackers[..2], false, ask).await.is_err());
}

#[tokio::test]
async fn tracker_after_the_eighth_can_supply_dictionary_and_ipv6_peers_through_socks() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut policy = crate::TorrentSettings::default();
    policy.connection.proxy = Some(listener.local_addr().unwrap().to_string());
    let server = tokio::spawn(async move {
        for _ in 0..9 {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let name = socks_tracker(&mut tcp).await;
            let mut header = vec![];
            while !header.ends_with(b"\r\n\r\n") {
                header.push(tcp.read_u8().await.unwrap());
            }
            let mut body = b"d5:peers0:e".to_vec();
            if name == b"tracker9.invalid" {
                body = b"d5:peersld2:ip7:1.1.1.14:porti6881eee6:peers618:".to_vec();
                body.extend("2001:4860::1".parse::<std::net::Ipv6Addr>().unwrap().octets());
                body.extend(6881u16.to_be_bytes());
                body.push(b'e');
            }
            tcp.write_all(
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
            )
            .await
            .unwrap();
            tcp.write_all(&body).await.unwrap();
        }
    });
    let urls: Vec<_> = (1..=9).map(|i| format!("http://tracker{i}.invalid/announce")).collect();
    let ask = Announce { hash: [7; 20], id: [8; 20], port: 1234, left: 45, ..Default::default() };
    let (peers, _) = Session::default().announce(&policy, &urls, false, ask).await.unwrap();
    assert_eq!(peers, ["1.1.1.1:6881", "[2001:4860::1]:6881"].map(|p| p.parse::<SocketAddr>().unwrap()));
    server.await.unwrap();
}

#[cfg(test)]
async fn socks_request(tcp: &mut TcpStream) -> u8 {
    assert_eq!(tcp.read_u8().await.unwrap(), 5);
    let mut methods = vec![0; tcp.read_u8().await.unwrap() as usize];
    tcp.read_exact(&mut methods).await.unwrap();
    assert!(methods.contains(&0));
    tcp.write_all(&[5, 0]).await.unwrap();
    let mut request = [0; 4];
    tcp.read_exact(&mut request).await.unwrap();
    assert_eq!(&request[..3], &[5, 1, 0]);
    request[3]
}

#[cfg(test)]
async fn socks_tracker(tcp: &mut TcpStream) -> Vec<u8> {
    assert_eq!(socks_request(tcp).await, 3);
    let mut name = vec![0; tcp.read_u8().await.unwrap() as usize];
    tcp.read_exact(&mut name).await.unwrap();
    assert_eq!(tcp.read_u16().await.unwrap(), 80);
    tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
    name
}

#[cfg(test)]
pub(super) async fn test_proxy(listener: tokio::net::TcpListener, target: SocketAddr, relay: Option<SocketAddr>) {
    for http in [true, false] {
        let (mut tcp, _) = listener.accept().await.unwrap();
        if http {
            assert_eq!(socks_tracker(&mut tcp).await, b"tracker.invalid");
        } else {
            assert_eq!(socks_request(&mut tcp).await, 1);
            let ip = std::net::Ipv4Addr::from(tcp.read_u32().await.unwrap());
            assert_eq!(SocketAddr::new(ip.into(), tcp.read_u16().await.unwrap()), target);
            tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
        }
        if http {
            let mut header = vec![];
            while !header.ends_with(b"\r\n\r\n") {
                header.push(tcp.read_u8().await.unwrap());
            }
            if relay.is_none() {
                assert!(String::from_utf8(header).unwrap().contains("uploaded=45"));
            }
            let content = b"d8:intervali120e5:peers12:\x01\x01\x01\x01\x1a\xe1\x7f\x00\x00\x01\x1a\xe1e";
            tcp.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", content.len()).as_bytes())
                .await
                .unwrap();
            tcp.write_all(content).await.unwrap();
        } else if let Some(addr) = relay {
            let mut local = TcpStream::connect(addr).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut local).await;
        } else {
            tcp.write_all(b"ok").await.unwrap();
        }
    }
}

#[test]
fn private_tracker_counts_each_proxied_download_and_only_completes_the_full_torrent() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("pair");
    std::fs::create_dir(&folder).unwrap();
    let data = vec![42; 262144];
    std::fs::write(folder.join("first"), &data).unwrap();
    std::fs::write(folder.join("second"), vec![7; data.len()]).unwrap();
    let torrent = crate::Torrent::create(
        &folder,
        &dir.path().join("pair.torrent"),
        &["http://tracker.invalid/announce?key=local".into()],
        true,
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let node = crate::Nova::open(dir.path().join("reader")).unwrap();
    node.set_extension(BITTORRENT, true).unwrap();
    node.set_connection_settings(crate::ConnectionSettings {
        proxy: Some(listener.local_addr().unwrap().to_string()),
        ..Default::default()
    })
    .unwrap();
    let server = rt.spawn(async move {
        for (session, events) in [["started", "stopped", ""], ["started", "completed", "stopped"]].iter().enumerate() {
            let mut identity = None;
            for &event in events.iter().filter(|s| !s.is_empty()) {
                let (mut tcp, _) = listener.accept().await.unwrap();
                assert_eq!(socks_tracker(&mut tcp).await, b"tracker.invalid");
                let mut header = vec![];
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(tcp.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                let query = header.split_whitespace().nth(1).unwrap().split_once('?').unwrap().1;
                let args: HashMap<_, _> = query.split('&').map(|p| p.split_once('=').unwrap()).collect();
                assert_eq!(args["key"], "local");
                assert_eq!(args["event"], event);
                assert_eq!(identity.get_or_insert_with(|| args["peer_id"].to_owned()), args["peer_id"]);
                let fetched = if event == "started" { 0 } else { 262144 };
                assert_eq!(args["downloaded"], fetched.to_string());
                assert_eq!(args["left"], ((2 - session) * 262144 - fetched).to_string());
                let body = b"d8:intervali120e5:peers6:\x01\x01\x01\x01\x1a\xe1e";
                tcp.write_all(
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len())
                        .as_bytes(),
                )
                .await
                .unwrap();
                tcp.write_all(body).await.unwrap();
                if event != "started" {
                    continue;
                }
                let (mut peer, _) = listener.accept().await.unwrap();
                assert_eq!(socks_request(&mut peer).await, 1);
                assert_eq!(peer.read_u32().await.unwrap(), 0x01010101);
                assert_eq!(peer.read_u16().await.unwrap(), 6881);
                peer.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
                let mut hello = [0u8; 68];
                peer.read_exact(&mut hello).await.unwrap();
                hello[48..].fill(3);
                peer.write_all(&hello).await.unwrap();
                peer.write_all(&[0, 0, 0, 2, 5, 0xc0, 0, 0, 0, 1, 1]).await.unwrap();
                while let Ok(len) = peer.read_u32().await {
                    let mut msg = vec![0; len as usize];
                    peer.read_exact(&mut msg).await.unwrap();
                    if msg.first() != Some(&6) {
                        continue;
                    }
                    let size = u32::from_be_bytes(msg[9..13].try_into().unwrap());
                    let byte = if msg[4] == 0 { 42 } else { 7 };
                    peer.write_u32(9 + size).await.unwrap();
                    peer.write_u8(7).await.unwrap();
                    peer.write_all(&msg[1..9]).await.unwrap();
                    peer.write_all(&vec![byte; size as usize]).await.unwrap();
                }
            }
        }
    });
    let hit = node.torrent_download(&torrent).unwrap();
    let out = dir.path().join("out");
    for name in ["first", "second"] {
        node.download(&hit, &[name.to_owned()], Some(&out), |_| {}).unwrap();
        assert_eq!(std::fs::read(out.join("pair").join(name)).unwrap(), std::fs::read(folder.join(name)).unwrap());
    }
    rt.block_on(async { timeout(Duration::from_secs(4), server).await.unwrap().unwrap() });
}

#[tokio::test]
async fn bound_downloads_accept_tcp_and_utp_on_the_advertised_port() {
    let tmp = tempfile::tempdir().unwrap();
    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    let mut policy = crate::TorrentSettings::default();
    policy.connection.bind_ip = Some(ip);
    let swarm = Swarm { infohash: vec![7; 20].into(), trackers: vec![], private: false, unit: 16384, total: 16384 };
    let (port, mut incoming) = listen(&policy, &swarm, [1; 20], 0, Limits::of(tmp.path())).await.unwrap();
    for protocol in [crate::PeerProtocol::Tcp, crate::PeerProtocol::Utp] {
        policy.protocol = protocol;
        let work = async {
            let send = async {
                let (mut socket, _utp) = dial(&policy, SocketAddr::new(ip, port)).await.unwrap();
                let mut hello = [0; 68];
                hello[..20].copy_from_slice(HELLO);
                hello[28..48].fill(7);
                hello[48..].fill(2);
                socket.write_all(&hello).await.unwrap();
                socket.read_exact(&mut hello).await.unwrap();
                assert_eq!(&hello[48..], &[1; 20]);
                socket.write_all(&[0, 0, 0, 1, 1]).await.unwrap();
                socket.flush().await.unwrap();
                socket
            };
            let (peer, _stream) = tokio::join!(incoming.next(), send);
            let peer = peer.unwrap();
            assert_eq!(peer.stats.addr.ip(), ip);
            assert_eq!(peer._utp.is_some(), protocol == crate::PeerProtocol::Utp);
        };
        timeout(Duration::from_secs(6), work).await.unwrap();
    }
}

#[tokio::test]
async fn seeding_updates_keep_the_peer_id_and_only_start_once() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut policy = crate::TorrentSettings::default();
    policy.connection.proxy = Some(listener.local_addr().unwrap().to_string());
    let server = tokio::spawn(async move {
        for (uploaded, event) in [(0, Some("started")), (100, None), (200, Some("stopped"))] {
            let (mut tcp, _) = listener.accept().await.unwrap();
            assert_eq!(socks_tracker(&mut tcp).await, b"tracker.invalid");
            let mut header = vec![];
            while !header.ends_with(b"\r\n\r\n") {
                header.push(tcp.read_u8().await.unwrap());
            }
            let header = String::from_utf8(header).unwrap();
            assert!(header.contains(&format!("&uploaded={uploaded}&downloaded=0&left=0")));
            assert!(header.contains("peer_id=%08%08%08"));
            assert_eq!(header.contains("&event="), event.is_some());
            if let Some(event) = event {
                assert!(header.contains(&format!("&event={event}")));
            }
            let body = b"d8:intervali120e5:peers0:e";
            tcp.write_all(
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
            )
            .await
            .unwrap();
            tcp.write_all(body).await.unwrap();
        }
    });
    let urls = ["http://tracker.invalid/a".to_string(), "http://second.invalid/a".to_string()];
    let mut session = Session::default();
    let mut ask = Announce { hash: [7; 20], id: [8; 20], port: 1234, ..Default::default() };
    session.announce(&policy, &urls, true, ask).await.unwrap();
    ask.uploaded = 100;
    session.announce(&policy, &urls, true, ask).await.unwrap();
    ask.uploaded = 200;
    session.finish(&policy, ask, false).await;
    timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
}
