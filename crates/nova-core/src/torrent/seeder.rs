//! Seeds torrents straight from the files that Nova stores, so a seeded file takes no space of its own.
//! The BitTorrent client downloads, but it cannot serve v2 torrents and would need a copy of its own to seed.
use super::{
    ledger::{self, Seed},
    pieces::Layout,
    swarm, Count,
};
use crate::{
    bencode::{self, PieceHashes, Value},
    files::{FileStore, Hash},
    merkle::{self, LEAF},
    protocol::{err, hash},
    throttle::Limits,
};
use futures::StreamExt;
use librqbit::dht::{Dht, DhtBuilder, Id20};
use librqbit_dualstack_sockets::{BindOpts, TcpListener};
use librqbit_tracker_comms::{TorrentStatsProvider, TrackerComms, TrackerCommsStats, UdpTrackerClient};
use librqbit_utp::{SocketOpts, UtpSocketUdp};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
    time::{sleep, timeout},
};
use tokio_util::sync::{CancellationToken, DropGuard};

type Key = [u8; 20];

const CONNECTIONS: usize = 200;
const PER_TORRENT: usize = 50;
/// Peers that get data at the same time. The others take turns with them.
const SLOTS: usize = 20;
const TURN: Duration = Duration::from_secs(45);
const DIAL: Duration = Duration::from_secs(6);
/// Peers say something at least every two minutes.
const QUIET: Duration = Duration::from_secs(150);
const KEEPALIVE: Duration = Duration::from_secs(90);
/// How long a peer may stay that wants nothing.
const UNINTERESTED: Duration = Duration::from_secs(120);
const REDIAL: Duration = Duration::from_secs(20 * 60);
/// A peer that hung up this soon may have had another connection to this device, and is called again earlier.
const BRIEF: Duration = Duration::from_secs(10);
/// Trackers are looked up again after this time, as their addresses change.
const LOOKUP: Duration = Duration::from_secs(3 * 60 * 60);
/// How often the DHT is told of a torrent, and how long that may take.
const DHT_AGAIN: Duration = Duration::from_secs(15 * 60);
const DHT_SEARCH: Duration = Duration::from_secs(30);
const DHT_AT_ONCE: usize = 8;

const MAX_REQUEST: u32 = 128 * 1024;
const MAX_QUEUE: usize = 1024;
/// Requests come in order, so this much is read from the disk at once.
const AHEAD: u64 = 256 * 1024;
const METADATA_PART: usize = 16 * 1024;
/// The number by which peers ask this device for the info dictionary.
const METADATA: u8 = 2;

const CHOKE: u8 = 0;
const UNCHOKE: u8 = 1;
const INTERESTED: u8 = 2;
const NOT_INTERESTED: u8 = 3;
const HAVE: u8 = 4;
const BITFIELD: u8 = 5;
const REQUEST: u8 = 6;
const PIECE: u8 = 7;
const CANCEL: u8 = 8;
const EXTENDED: u8 = 20;
const HASH_REQUEST: u8 = 21;
const HASHES: u8 = 22;
const HASH_REJECT: u8 = 23;

struct Part {
    start: u64,
    end: u64,
    padding: bool,
    root: Option<Hash>,
}

/// The hashes of a v2 torrent, which peers can ask for.
struct Trees {
    layout: Layout,
    /// The files by the root of their tree.
    files: HashMap<Hash, usize>,
}

struct Torrent {
    seed: Seed,
    name: String,
    key: Key,
    private: bool,
    unit: u64,
    total: u64,
    parts: Vec<Part>,
    pieces: u32,
    bits: Vec<u8>,
    /// Bytes that are not on this device.
    missing: u64,
    v2: bool,
    /// The size of the info dictionary, or zero if peers may not ask for it.
    metadata: usize,
    trees: OnceLock<Option<Trees>>,
    uploaded: AtomicU64,
    peers: AtomicUsize,
    /// Addresses that were tried, and when.
    tried: Mutex<HashMap<SocketAddr, Instant>>,
    announced: Mutex<Option<Instant>>,
    stop: CancellationToken,
}

impl Torrent {
    fn load(store: &FileStore, seed: &Seed) -> Result<Self, String> {
        let source = &seed.source;
        let info = store.get(&hash(&source.info_root)?).map_err(err)?.ok_or("Missing torrent dictionary")?;
        let layout = Layout::parse(&info, source)?;
        let v2 = matches!(layout.hashes, PieceHashes::Merkle(_));
        let metadata = match (layout.private, v2) {
            (true, _) => 0,
            (_, false) => info.len(),
            (_, true) => info_of(&info)?.len(),
        };
        let mut parts = Vec::with_capacity(layout.offsets.len());
        for (i, &(start, end, padding)) in layout.offsets.iter().enumerate() {
            let held = seed.files.get(&(i as u64)).filter(|(_, size)| *size == end - start);
            let held = held.filter(|(root, size)| store.size(root).is_ok_and(|n| n == Some(*size)));
            parts.push(Part { start, end, padding, root: held.map(|(root, _)| *root) });
        }
        let pieces = u32::try_from(layout.total.div_ceil(layout.unit)).map_err(err)?;
        let mut torrent = Self {
            seed: seed.clone(),
            name: layout.name,
            key: source.infohash[..20].try_into().map_err(err)?,
            private: layout.private,
            unit: layout.unit,
            total: layout.total,
            missing: parts.iter().filter(|p| !p.padding && p.root.is_none()).map(|p| p.end - p.start).sum(),
            parts,
            pieces,
            bits: vec![0; pieces.div_ceil(8) as usize],
            v2,
            metadata,
            trees: OnceLock::new(),
            uploaded: AtomicU64::new(0),
            peers: AtomicUsize::new(0),
            tried: Mutex::default(),
            announced: Mutex::default(),
            stop: CancellationToken::new(),
        };
        for i in 0..pieces {
            let start = u64::from(i) * torrent.unit;
            if torrent.overlap(start, start + torrent.size(i)).all(|p| p.padding || p.root.is_some()) {
                torrent.bits[i as usize / 8] |= 128 >> (i % 8);
            }
        }
        if torrent.bits.iter().all(|b| *b == 0) {
            return Err("No complete piece is stored here".into());
        }
        Ok(torrent)
    }

    fn overlap(&self, start: u64, end: u64) -> impl Iterator<Item = &Part> {
        let first = self.parts.partition_point(|p| p.end <= start);
        self.parts[first..].iter().take_while(move |p| p.start < end).filter(|p| p.start < p.end)
    }

    /// Files of a v2 torrent do not share pieces, so each can end in a short one.
    fn size(&self, piece: u32) -> u64 {
        let start = u64::from(piece) * self.unit;
        let end = if self.v2 { self.overlap(start, start + 1).next().map_or(start, |p| p.end) } else { self.total };
        (end - start).min(self.unit)
    }

    fn has(&self, piece: u32) -> bool {
        piece < self.pieces && self.bits[piece as usize / 8] & (128 >> (piece % 8)) != 0
    }

    fn read(&self, store: &FileStore, start: u64, end: u64) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; (end - start) as usize];
        for part in self.overlap(start, end).filter(|p| !p.padding) {
            let root = part.root.ok_or(io::ErrorKind::NotFound)?;
            let (from, to) = (part.start.max(start), part.end.min(end));
            let mut file = File::open(store.path(&root))?;
            file.seek(SeekFrom::Start(from - part.start))?;
            file.read_exact(&mut bytes[(from - start) as usize..(to - start) as usize])?;
        }
        Ok(bytes)
    }

    fn info(&self, store: &FileStore) -> Result<Vec<u8>, String> {
        let bytes = store.get(&hash(&self.seed.source.info_root)?).map_err(err)?.ok_or("Missing torrent dictionary")?;
        if self.v2 {
            info_of(&bytes)
        } else {
            Ok(bytes)
        }
    }

    fn trees(&self, store: &FileStore) -> Option<&Trees> {
        let load = || {
            let source = &self.seed.source;
            let info = store.get(&hash(&source.info_root).ok()?).ok()??;
            let layout = Layout::parse(&info, source).ok()?;
            let PieceHashes::Merkle(pieces) = &layout.hashes else { return None };
            let mut files = HashMap::new();
            for (i, &(start, end, _)) in layout.offsets.iter().enumerate().filter(|(_, o)| o.0 < o.1) {
                let own = &pieces[layout.indices(&(start..end)).start as usize..][..self.span(end - start)];
                let root = match own {
                    [one] => one.root,
                    all => {
                        let layer: Vec<u8> = all.iter().flat_map(|p| p.root).collect();
                        merkle::layer_root(&layer, all[0].height)?
                    }
                };
                files.entry(root).or_insert(i);
            }
            Some(Trees { layout, files })
        };
        self.trees.get_or_init(load).as_ref()
    }

    fn span(&self, size: u64) -> usize {
        size.div_ceil(self.unit) as usize
    }

    /// Nodes of a file's hash tree and the siblings that prove them, as BEP 52 has it.
    fn hashes(&self, store: &FileStore, ask: &[u8]) -> Option<Vec<u8>> {
        let field = |i: usize| Some(u32::from_be_bytes(ask.get(32 + 4 * i..36 + 4 * i)?.try_into().ok()?));
        let (base, index, length, proof) = (field(0)?, u64::from(field(1)?), u64::from(field(2)?), field(3)?);
        let trees = self.trees(store)?;
        let file = *trees.files.get(&<Hash>::try_from(&ask[..32]).ok()?)?;
        let part = self.parts.get(file)?;
        let leaves = (part.end - part.start).div_ceil(LEAF);
        let height = leaves.next_power_of_two().ilog2();
        if !(2..=8192).contains(&length)
            || !length.is_power_of_two()
            || base > height
            || !index.is_multiple_of(length)
            || index + length > leaves.next_power_of_two() >> base
            || proof > height - base
        {
            return None;
        }
        let PieceHashes::Merkle(pieces) = &trees.layout.hashes else { return None };
        let first = trees.layout.indices(&(part.start..part.end)).start as usize;
        let pieces = &pieces[first..][..self.span(part.end - part.start)];
        let layer = if pieces.len() > 1 { u32::from(pieces[0].height) } else { u32::MAX };
        let node = |level: u32, i: u64| -> Option<Hash> {
            if level >= layer {
                let (from, to) = ((i << (level - layer)) as usize, ((i + 1) << (level - layer)) as usize);
                let count = pieces.len();
                let mut known = pieces[from.min(count)..to.min(count)].iter().map(|p| p.root);
                return Some(merkle::fold(&mut known, layer as u8, (level - layer) as u8));
            }
            let (from, to) = ((i << level).min(leaves) * LEAF, ((i + 1) << level).min(leaves) * LEAF);
            let end = part.end - part.start;
            let bytes = self.read(store, part.start + from.min(end), part.start + to.min(end)).ok()?;
            let mut blocks = bytes.chunks(LEAF as usize).map(merkle::leaf);
            Some(merkle::fold(&mut blocks, 0, level as u8))
        };
        let mut out = vec![];
        for i in index..index + length {
            out.extend(node(base, i)?);
        }
        // The first levels follow from the nodes that were asked for.
        for level in length.ilog2()..=proof {
            let sibling = (index >> level) ^ 1;
            if base + level < height {
                out.extend(node(base + level, sibling)?);
            }
        }
        Some(out)
    }
}

/// The info dictionary of a v2 torrent, which is stored with the hashes of its pieces.
fn info_of(torrent: &[u8]) -> Result<Vec<u8>, String> {
    Ok(bencode::encode(bencode::decode(torrent)?.get("info").ok_or("Invalid torrent dictionary")?))
}

/// What seeds one torrent.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Seeding {
    /// In hexadecimal.
    pub infohash: String,
    pub name: String,
    pub size: u64,
    pub uploaded: u64,
    pub peers: usize,
}

struct Swarms {
    base: PathBuf,
    store: FileStore,
    torrents: RwLock<HashMap<Key, Arc<Torrent>>>,
    id: Key,
    /// Where others reach this device.
    port: u16,
    utp: Option<Arc<UtpSocketUdp>>,
    limits: Arc<Limits>,
    connections: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    /// Peers that wait for a slot.
    waiting: AtomicUsize,
    offline: bool,
    stop: CancellationToken,
}

/// Seeds until it is dropped.
pub(crate) struct Seeder {
    swarms: Arc<Swarms>,
    _stop: DropGuard,
}

impl Seeder {
    /// Listen at a port, for IPv6 too where the computer has it. Only tests stay offline.
    pub async fn start(store: FileStore, port: u16, forward: bool, offline: bool) -> Result<Self, String> {
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let (listener, fixed) = listen(port)?;
        let port = listener.bind_addr().port();
        let opts = SocketOpts { cancellation_token: stop.clone(), ..Default::default() };
        let utp = UtpSocketUdp::new_udp_with_opts(listener.bind_addr(), opts, Default::default()).await;
        let utp = utp.map_err(|e| eprintln!("BitTorrent over UDP: {e}")).ok();
        let base = store.base().to_owned();
        let swarms = Arc::new(Swarms {
            limits: Limits::of(&base),
            base,
            store,
            torrents: RwLock::default(),
            id: super::peer_id(),
            port,
            utp,
            connections: Arc::new(Semaphore::new(CONNECTIONS)),
            slots: Arc::new(Semaphore::new(SLOTS)),
            waiting: AtomicUsize::new(0),
            offline,
            stop: stop.clone(),
        });
        tokio::spawn(until(stop.clone(), swarms.clone().accept(listener)));
        if let Some(utp) = swarms.utp.clone() {
            tokio::spawn(until(stop.clone(), swarms.clone().accept_utp(utp)));
        }
        if !offline {
            tokio::spawn(until(stop.clone(), swarms.clone().tell_dht()));
            if forward && fixed {
                super::router::forward(port, stop.clone());
            }
        }
        Ok(Self { swarms, _stop: guard })
    }

    /// Seed these torrents and no others.
    pub fn set(&self, seeds: Vec<Seed>) {
        let mut wanted: BTreeMap<Key, Seed> = BTreeMap::new();
        for seed in seeds {
            if let Some(key) = seed.source.infohash.get(..20).and_then(|k| k.try_into().ok()) {
                wanted.insert(key, seed);
            }
        }
        let mut torrents = self.swarms.torrents.write().unwrap();
        torrents.retain(|key, torrent| {
            let same = wanted.get(key) == Some(&torrent.seed);
            if !same {
                torrent.stop.cancel();
            }
            same
        });
        wanted.retain(|key, _| !torrents.contains_key(key));
        drop(torrents);
        for (key, seed) in wanted {
            let torrent = match Torrent::load(&self.swarms.store, &seed) {
                Ok(torrent) => Arc::new(Torrent { stop: self.swarms.stop.child_token(), ..torrent }),
                Err(e) => {
                    eprintln!("Seeding {}: {e}", hex::encode(key));
                    continue;
                }
            };
            self.swarms.torrents.write().unwrap().insert(key, torrent.clone());
            if !self.swarms.offline {
                tokio::spawn(until(torrent.stop.clone(), self.swarms.clone().announce(torrent)));
            }
        }
    }

    /// Whether all files that are seeded are still there.
    pub fn is_intact(&self) -> bool {
        let store = &self.swarms.store;
        let held = |t: &Torrent| {
            t.parts.iter().all(|p| p.root.is_none_or(|r| store.size(&r).is_ok_and(|n| n == Some(p.end - p.start))))
        };
        self.swarms.torrents.read().unwrap().values().all(|t| held(t))
    }

    pub fn status(&self) -> Vec<Seeding> {
        let torrents = self.swarms.torrents.read().unwrap();
        let mut all: Vec<_> = torrents
            .values()
            .map(|t| Seeding {
                infohash: hex::encode(&t.seed.source.infohash),
                name: t.name.clone(),
                size: t.parts.iter().filter(|p| p.root.is_some()).map(|p| p.end - p.start).sum(),
                uploaded: t.uploaded.load(Relaxed),
                peers: t.peers.load(Relaxed),
            })
            .collect();
        all.sort_by(|a, b| a.infohash.cmp(&b.infohash));
        all
    }

    #[cfg(test)]
    pub async fn hashes(&self, key: &[u8], ask: &[u8]) -> Option<Vec<u8>> {
        let torrent = self.swarms.torrents.read().unwrap()[&key[..20]].clone();
        torrent.hashes(&self.swarms.store, ask)
    }

    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.swarms.port
    }
}

/// Listen at this port or at another one, on all addresses or only IPv4. Returns whether it got the port.
pub(super) fn listen(port: u16) -> Result<(TcpListener, bool), String> {
    let mut last = String::new();
    for (port, v6) in [(port, true), (port, false), (0, true), (0, false)] {
        let ip: std::net::IpAddr =
            if v6 { std::net::Ipv6Addr::UNSPECIFIED.into() } else { std::net::Ipv4Addr::UNSPECIFIED.into() };
        let opts = BindOpts { request_dualstack: v6, ..Default::default() };
        match TcpListener::bind_tcp(SocketAddr::new(ip, port), opts) {
            Ok(listener) => return Ok((listener, port != 0)),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("Nova cannot listen for BitTorrent peers. {last}"))
}

async fn until(stop: CancellationToken, work: impl std::future::Future<Output = ()>) {
    tokio::select! {
        _ = stop.cancelled() => (),
        _ = work => (),
    }
}

fn frame(id: u8, parts: &[&[u8]]) -> Vec<u8> {
    let size = 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(4 + size);
    out.extend((size as u32).to_be_bytes());
    out.push(id);
    parts.iter().for_each(|p| out.extend_from_slice(p));
    out
}

struct Announced(Arc<Torrent>);

impl TorrentStatsProvider for Announced {
    fn get(&self) -> TrackerCommsStats {
        // Trackers that keep accounts add up what is downloaded, so this leaves out what an earlier run did.
        let uploaded_bytes = self.0.uploaded.load(Relaxed);
        TrackerCommsStats { uploaded_bytes, total_bytes: self.0.missing, ..Default::default() }
    }
}

impl Swarms {
    async fn accept(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((tcp, _)) => {
                    let _ = tcp.set_nodelay(true);
                    let (read, write) = tcp.into_split();
                    self.clone().welcome(read, write);
                }
                // Out of file handles, for example.
                Err(_) => sleep(Duration::from_millis(200)).await,
            }
        }
    }

    async fn accept_utp(self: Arc<Self>, utp: Arc<UtpSocketUdp>) {
        while let Ok(stream) = utp.accept().await {
            let (read, write) = stream.split();
            self.clone().welcome(read, write);
        }
    }

    fn welcome<R, W>(self: Arc<Self>, mut read: R, mut write: W)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let Ok(permit) = self.connections.clone().try_acquire_owned() else { return };
        tokio::spawn(until(self.stop.clone(), async move {
            let _permit = permit;
            let mut hello = [0; 68];
            if !matches!(timeout(DIAL, read.read_exact(&mut hello)).await, Ok(Ok(_))) || hello[..20] != *swarm::HELLO {
                return;
            }
            let torrent = self.torrents.read().unwrap().get(&hello[28..48]).cloned();
            let Some(torrent) = torrent.filter(|_| hello[48..] != self.id) else { return };
            if write.write_all(&self.hello(&torrent)).await.is_ok() {
                self.talk(&torrent, &hello, read, write).await;
            }
        }));
    }

    fn hello(&self, torrent: &Torrent) -> [u8; 68] {
        let mut hello = [0; 68];
        hello[..20].copy_from_slice(swarm::HELLO);
        hello[25] = 0x10;
        if torrent.v2 {
            hello[27] = 0x10;
        }
        hello[28..48].copy_from_slice(&torrent.key);
        hello[48..].copy_from_slice(&self.id);
        hello
    }

    /// Connect to a peer that may want something, unless it was tried a while ago.
    fn consider(self: &Arc<Self>, torrent: &Arc<Torrent>, peer: SocketAddr) {
        if !(self.offline || swarm::public(peer)) || torrent.peers.load(Relaxed) >= PER_TORRENT {
            return;
        }
        {
            let mut tried = torrent.tried.lock().unwrap();
            if tried.get(&peer).is_some_and(|at| at.elapsed() < REDIAL) {
                return;
            }
            if tried.len() >= 4096 {
                tried.retain(|_, at| at.elapsed() < REDIAL);
            }
            // Leave room for peers that connect by themselves.
            if self.connections.available_permits() <= CONNECTIONS / 4 || tried.len() >= 4096 {
                return;
            }
            tried.insert(peer, Instant::now());
        }
        let Ok(permit) = self.connections.clone().try_acquire_owned() else { return };
        let (this, torrent) = (self.clone(), torrent.clone());
        tokio::spawn(until(torrent.stop.clone(), async move {
            let _permit = permit;
            sleep(swarm::turn(peer)).await;
            let begun;
            if let Ok(Ok(tcp)) = timeout(DIAL, TcpStream::connect(peer)).await {
                let _ = tcp.set_nodelay(true);
                let (read, write) = tcp.into_split();
                begun = Instant::now();
                this.greet(&torrent, read, write).await;
            } else {
                let Some(utp) = &this.utp else { return };
                let Ok(Ok(stream)) = timeout(DIAL, utp.connect(peer)).await else { return };
                let (read, write) = stream.split();
                begun = Instant::now();
                this.greet(&torrent, read, write).await;
            }
            if begun.elapsed() < BRIEF {
                torrent.tried.lock().unwrap().remove(&peer);
            }
        }));
    }

    async fn greet<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(&self, torrent: &Torrent, mut read: R, mut write: W) {
        let mut hello = [0; 68];
        let work = async {
            write.write_all(&self.hello(torrent)).await?;
            read.read_exact(&mut hello).await
        };
        let right = matches!(timeout(DIAL, work).await, Ok(Ok(_)))
            && hello[..20] == *swarm::HELLO
            && hello[28..48] == torrent.key
            && hello[48..] != self.id;
        if right {
            self.talk(torrent, &hello, read, write).await;
        }
    }

    /// Serve a peer until it has enough.
    async fn talk<R, W>(&self, torrent: &Torrent, hello: &[u8; 68], mut read: R, write: W)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let _count = Count::new(&torrent.peers);
        let (send, receive) = mpsc::channel(256);
        // A bitfield is the largest message of a peer that sends no data.
        let most = (torrent.bits.len() + 1).max(256 * 1024);
        let listen = async {
            loop {
                let size = timeout(QUIET, read.read_u32()).await.ok()?.ok()? as usize;
                if size > most {
                    return None::<()>;
                }
                let mut message = vec![0; size];
                timeout(QUIET, read.read_exact(&mut message)).await.ok()?.ok()?;
                if size > 0 {
                    send.send(message).await.ok()?;
                }
            }
        };
        let mut peer = Peer {
            swarms: self,
            torrent,
            write,
            queue: VecDeque::new(),
            bits: vec![0; torrent.bits.len()],
            interested: false,
            since: Instant::now(),
            sent: Instant::now(),
            metadata: None,
            info: None,
            ahead: (0, vec![]),
        };
        let extended = hello[25] & 0x10 != 0;
        tokio::select! {
            _ = torrent.stop.cancelled() => (),
            _ = listen => (),
            _ = peer.serve(extended, receive) => (),
        }
    }

    /// Tell the trackers of a torrent, and meet the peers that they know.
    async fn announce(self: Arc<Self>, torrent: Arc<Torrent>) {
        let mut pause = Duration::from_secs(30);
        loop {
            let trackers = ledger::with_trackers(&self.base, &torrent.seed.source).trackers;
            if trackers.is_empty() {
                return;
            }
            let count = trackers.len();
            let found = futures::future::join_all(trackers.iter().map(|t| swarm::tracker(t))).await;
            let mut found: Vec<_> = found
                .into_iter()
                .flatten()
                .filter_map(|(mut url, addr)| {
                    if url.scheme() == "udp" {
                        url.set_ip_host(addr.ip()).ok()?;
                    }
                    Some(url)
                })
                .collect();
            // A computer can be offline when Nova starts, or have no name server.
            let complete = found.len() == count;
            if torrent.private {
                found.truncate(1);
            }
            let end = tokio::time::Instant::now() + if complete { LOOKUP } else { pause };
            pause = (pause * 2).min(LOOKUP);
            let found: HashSet<_> = found.into_iter().collect();
            if let (false, Ok(client), Ok(udp)) =
                (found.is_empty(), swarm::http(), UdpTrackerClient::new(self.stop.child_token(), None).await)
            {
                let stats = Box::new(Announced(torrent.clone()));
                let (key, id) = (Id20::new(torrent.key), Id20::new(self.id));
                if let Some(mut peers) = TrackerComms::start(key, id, found, stats, None, self.port, client, udp) {
                    while let Ok(Some(peer)) = tokio::time::timeout_at(end, peers.next()).await {
                        self.consider(&torrent, peer);
                    }
                }
            }
            tokio::time::sleep_until(end).await;
        }
    }

    /// Tell the DHT of each torrent now and then.
    async fn tell_dht(self: Arc<Self>) {
        let mut dht: Option<Dht> = None;
        loop {
            let mut due: Vec<_> = self.torrents.read().unwrap().values().filter(|t| !t.private).cloned().collect();
            due.retain(|t| t.announced.lock().unwrap().is_none_or(|at| at.elapsed() >= DHT_AGAIN));
            due.sort_by_key(|t| *t.announced.lock().unwrap());
            due.truncate(DHT_AT_ONCE);
            if due.is_empty() {
                sleep(Duration::from_secs(3)).await;
                continue;
            }
            if dht.is_none() {
                match DhtBuilder::new().await {
                    Ok(new) => dht = Some(new),
                    Err(_) => {
                        sleep(Duration::from_secs(60)).await;
                        continue;
                    }
                }
            }
            let Some(node) = &dht else { continue };
            let this = &self;
            let search = |torrent: Arc<Torrent>| async move {
                *torrent.announced.lock().unwrap() = Some(Instant::now());
                let mut peers = node.get_peers(Id20::new(torrent.key), Some(this.port));
                let _ = timeout(DHT_SEARCH, async {
                    while let Some(peer) = peers.next().await {
                        this.consider(&torrent, peer);
                    }
                })
                .await;
            };
            futures::future::join_all(due.into_iter().map(search)).await;
        }
    }
}

struct Peer<'a, W> {
    swarms: &'a Swarms,
    torrent: &'a Torrent,
    write: W,
    /// Requests as piece, offset and size.
    queue: VecDeque<(u32, u32, u32)>,
    bits: Vec<u8>,
    interested: bool,
    /// When it last became interested or lost interest.
    since: Instant,
    sent: Instant,
    /// The number by which the peer takes the info dictionary.
    metadata: Option<u8>,
    info: Option<Vec<u8>>,
    /// Data that was read already, and its place in the torrent.
    ahead: (u64, Vec<u8>),
}

impl<W: AsyncWrite + Unpin> Peer<'_, W> {
    /// None ends the connection.
    async fn serve(&mut self, extended: bool, mut incoming: mpsc::Receiver<Vec<u8>>) -> Option<()> {
        let torrent = self.torrent;
        if extended {
            let about = self.about();
            self.send(&frame(EXTENDED, &[&[0], &about])).await?;
        }
        self.send(&frame(BITFIELD, &[&torrent.bits])).await?;
        let mut turn: Option<(OwnedSemaphorePermit, Instant)> = None;
        type Ask<'a> = futures::future::BoxFuture<'a, OwnedSemaphorePermit>;
        let mut asked: Option<Ask> = None;
        loop {
            // All that came in, as it may cancel a request.
            while let Ok(message) = incoming.try_recv() {
                self.receive(message).await?;
            }
            if !self.interested {
                (turn, asked) = (None, None);
                self.queue.clear();
            } else if turn.is_none() && asked.is_none() {
                let swarms = self.swarms;
                asked = Some(Box::pin(async move {
                    let _waiting = Count::new(&swarms.waiting);
                    // The semaphore is never closed.
                    swarms.slots.clone().acquire_owned().await.unwrap()
                }));
            }
            if turn.as_ref().is_some_and(|(_, at)| at.elapsed() > TURN) && self.swarms.waiting.load(Relaxed) > 0 {
                turn = None;
                self.queue.clear();
                self.send(&frame(CHOKE, &[])).await?;
                continue;
            }
            if turn.is_some() {
                if let Some(request) = self.queue.pop_front() {
                    self.upload(request).await?;
                    continue;
                }
            }
            tokio::select! {
                message = incoming.recv() => self.receive(message?).await?,
                permit = async { asked.as_mut().unwrap().await }, if asked.is_some() => {
                    (turn, asked) = (Some((permit, Instant::now())), None);
                    self.send(&frame(UNCHOKE, &[])).await?;
                }
                _ = sleep(Duration::from_secs(5)) => {
                    if !self.interested && self.since.elapsed() > UNINTERESTED {
                        return None;
                    }
                    if self.sent.elapsed() > KEEPALIVE {
                        self.send(&[0; 4]).await?;
                    }
                }
            }
        }
    }

    fn about(&self) -> Vec<u8> {
        let mut about = BTreeMap::new();
        let mut set = |key: &str, value| about.insert(key.as_bytes().to_vec(), value);
        let mut methods = BTreeMap::new();
        if self.torrent.metadata > 0 {
            methods.insert(b"ut_metadata".to_vec(), Value::Int(METADATA.into()));
            set("metadata_size", Value::Int(self.torrent.metadata as i64));
        }
        set("m", Value::Dict(methods));
        set("p", Value::Int(self.swarms.port.into()));
        set("reqq", Value::Int(MAX_QUEUE as i64 / 2));
        set("upload_only", Value::Int(1));
        set("v", Value::Bytes(concat!("Nova ", env!("CARGO_PKG_VERSION")).into()));
        bencode::encode(&Value::Dict(about))
    }

    async fn send(&mut self, bytes: &[u8]) -> Option<()> {
        self.sent = Instant::now();
        timeout(QUIET, self.write.write_all(bytes)).await.ok()?.ok()
    }

    /// Whether the peer has all that is here.
    fn is_satisfied(&self) -> bool {
        self.torrent.bits.iter().zip(&self.bits).all(|(own, other)| own & !other == 0)
    }

    async fn receive(&mut self, message: Vec<u8>) -> Option<()> {
        let (&id, body) = message.split_first()?;
        let fields = || body.as_chunks::<4>().0.iter().map(|b| u32::from_be_bytes(*b));
        match id {
            INTERESTED | NOT_INTERESTED => {
                if self.interested != (id == INTERESTED) {
                    self.interested = id == INTERESTED;
                    self.since = Instant::now();
                }
                if !self.interested && self.is_satisfied() {
                    return None;
                }
            }
            HAVE => {
                let piece = fields().next()?;
                *self.bits.get_mut(piece as usize / 8)? |= 128 >> (piece % 8);
                if !self.interested && self.is_satisfied() {
                    return None;
                }
            }
            BITFIELD => {
                if body.len() != self.bits.len() {
                    return None;
                }
                self.bits.copy_from_slice(body);
                if self.is_satisfied() {
                    return None;
                }
            }
            REQUEST | CANCEL => {
                let (Some(piece), Some(start), Some(size), 12) =
                    (fields().next(), fields().nth(1), fields().nth(2), body.len())
                else {
                    return None;
                };
                let request = (piece, start, size);
                if id == CANCEL {
                    self.queue.retain(|r| *r != request);
                    return Some(());
                }
                let end = u64::from(start) + u64::from(size);
                // Some clients ask for whole blocks where a file of a v2 torrent ends, and drop the zeros.
                let most = if self.torrent.v2 { self.torrent.unit } else { self.torrent.size(piece) };
                let valid = self.torrent.has(piece)
                    && (1..=MAX_REQUEST).contains(&size)
                    && end <= most
                    && self.queue.len() < MAX_QUEUE;
                if !valid {
                    return None;
                }
                self.queue.push_back(request);
            }
            EXTENDED => return self.extended(body).await,
            HASH_REQUEST if self.torrent.v2 && body.len() == 48 => {
                let torrent = self.torrent;
                let store = &self.swarms.store;
                let found = tokio::task::block_in_place(|| torrent.hashes(store, body));
                let reply = match &found {
                    Some(hashes) => frame(HASHES, &[body, hashes]),
                    None => frame(HASH_REJECT, &[body]),
                };
                self.swarms.limits.up().pay(reply.len()).await;
                self.send(&reply).await?;
            }
            _ => (),
        }
        Some(())
    }

    async fn extended(&mut self, body: &[u8]) -> Option<()> {
        let (&id, body) = body.split_first()?;
        if id == 0 {
            let about = bencode::decode(body).ok()?;
            let number = about.get("m").and_then(|m| m.get("ut_metadata")).and_then(Value::as_int);
            self.metadata = number.and_then(|n| u8::try_from(n).ok()).filter(|n| *n > 0);
            return Some(());
        }
        let (METADATA, Some(theirs), true) = (id, self.metadata, self.torrent.metadata > 0) else { return Some(()) };
        let ask = bencode::decode(body).ok()?;
        if ask.get("msg_type").and_then(Value::as_int) != Some(0) {
            return Some(());
        }
        let piece = ask.get("piece").and_then(Value::as_int)?;
        if self.info.is_none() {
            let (torrent, store) = (self.torrent, &self.swarms.store);
            self.info = Some(tokio::task::block_in_place(|| torrent.info(store)).ok()?);
        }
        let info = self.info.as_ref()?;
        let start = usize::try_from(piece).ok()?.checked_mul(METADATA_PART).filter(|n| *n < info.len())?;
        let part = &info[start..info.len().min(start + METADATA_PART)];
        let header = format!("d8:msg_typei1e5:piecei{piece}e10:total_sizei{}ee", info.len());
        let reply = frame(EXTENDED, &[&[theirs], header.as_bytes(), part]);
        self.swarms.limits.up().pay(reply.len()).await;
        self.send(&reply).await
    }

    async fn upload(&mut self, (piece, start, size): (u32, u32, u32)) -> Option<()> {
        let first = u64::from(piece) * self.torrent.unit;
        let (from, to) = (first + u64::from(start), first + u64::from(start) + u64::from(size));
        let held = self.ahead.0..self.ahead.0 + self.ahead.1.len() as u64;
        if !(held.start <= from && to <= held.end) {
            let end = (from + AHEAD).min(first + self.torrent.size(piece)).max(to);
            let (torrent, store) = (self.torrent, &self.swarms.store);
            // A damaged or removed file is found by the next look at what is seeded.
            self.ahead = (from, tokio::task::block_in_place(|| torrent.read(store, from, end)).ok()?);
        }
        let at = (from - self.ahead.0) as usize;
        let mut header = [0; 13];
        header[..4].copy_from_slice(&(size + 9).to_be_bytes());
        header[4] = PIECE;
        header[5..9].copy_from_slice(&piece.to_be_bytes());
        header[9..].copy_from_slice(&start.to_be_bytes());
        self.swarms.limits.up().pay(size as usize + header.len()).await;
        self.sent = Instant::now();
        let data = &self.ahead.1[at..at + size as usize];
        timeout(QUIET, async {
            self.write.write_all(&header).await?;
            self.write.write_all(data).await
        })
        .await
        .ok()?
        .ok()?;
        self.torrent.uploaded.fetch_add(size.into(), Relaxed);
        Some(())
    }
}
