use crate::{
    identity::{Id, Identity, Seal, Ticket, TicketName},
    net::{self, Endpoint, Server},
};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use socket2::{Domain, Protocol, Socket, Type};

pub(crate) mod find;
mod internet;
mod lan;
mod population;
pub use population::PeerEstimate;
pub(crate) mod seed;
pub use seed::DiscoveryConfig;
use seed::{Origin, Seeds};
pub(crate) const CAP: usize = 1024;
const CAP_PER_HOST: usize = 64;
const PROBES_PER_HOST: usize = 2;
const PORT: u16 = 47474;
const MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 99);
pub(crate) const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const PEER_TIMEOUT: Duration = Duration::from_secs(8);
/// Ping a verified peer this often while its HELLOs keep coming.
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(30);
/// HELLO alternates between multicast and broadcast. Where only one gets through, they are two intervals apart.
const HELLO_LAPSE: Duration = Duration::from_millis(4500);
const RESCAN: Duration = Duration::from_secs(30);
/// Check a peer's identity by TCP again if no sealed PONG has confirmed it for this long, and stop trusting it after
/// `PROOF_LIFETIME`.
pub(crate) const RECHECK: Duration = Duration::from_secs(60);
/// Ask for a sealed PONG once the last proof is this old, which makes it every ping of a peer on the LAN.
pub(crate) const RESEAL: Duration = Duration::from_secs(20);
pub(crate) const PROOF_LIFETIME: Duration = Duration::from_secs(90);
pub(crate) const PROBE_WORKERS: usize = 6;
pub(crate) const PROBE_QUEUE: usize = 64;
const MAGIC: &str = crate::protocol::DISCOVERY;

#[derive(Clone, Serialize)]
pub struct Peer {
    /// Set for a bridge endpoint, which has no Nova peer identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge: Option<&'static str>,
    pub id: String,
    pub addr: String,
    /// Display name advertised by the remote software, when available.
    #[serde(skip)]
    pub client: String,
    pub block_port: u16,
    pub last_seen_secs: u64,
    pub rtt_ms: Option<f64>,
    /// Bytes per second that this process gets from the peer and sends to it.
    #[serde(skip)]
    pub download_rate: u64,
    #[serde(skip)]
    pub upload_rate: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Want {
    pub topic: String,
    pub seq: u64,
    pub head: String,
    pub public: bool,
    /// New here or to most peers, so send it by every means at once.
    pub urgent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SyncKind {
    Want,
    Have,
}

#[derive(Clone, Debug)]
pub struct SyncEvent {
    pub kind: SyncKind,
    /// Empty for a stranger, who may ask but has no say.
    pub peer_id: String,
    pub from: SocketAddr,
    pub block_addr: Endpoint,
    pub topic: String,
    pub seq: u64,
    pub head: String,
}

#[derive(Clone)]
pub struct SyncHooks {
    /// What to announce on this tick, starting over with every index if most peers are new.
    pub wants: Arc<dyn Fn(bool) -> Vec<Want> + Send + Sync>,
    pub on_message: Arc<dyn Fn(SyncEvent) + Send + Sync>,
}

struct Live {
    id: Id,
    addr: SocketAddr,
    block_port: u16,
    age: Duration,
    rtt: Option<Duration>,
}

/// Whether a peer counts as online, from the time since its last PONG and its last HELLO on the LAN.
/// Anyone can forge a HELLO, so it only carries a verified peer to the next ping.
pub(crate) fn present(answered: Duration, heard: Option<Duration>, verified: bool) -> bool {
    answered < PEER_TIMEOUT
        || verified && answered < PING_INTERVAL + PEER_TIMEOUT && heard.is_some_and(|t| t < PEER_TIMEOUT)
}

/// Whether to ping on this tick. `proof` is the age of the verified identity, `waiting` an unanswered ping.
pub(crate) fn ping_due(answered: Duration, heard: Option<Duration>, proof: Option<Duration>, waiting: bool) -> bool {
    waiting || answered >= PING_INTERVAL || heard.is_none_or(|t| t >= HELLO_LAPSE) || proof.is_none_or(|t| t > RECHECK)
}

struct Seen {
    origin: Origin,
    /// The last HELLO on the LAN.
    heard: Option<Instant>,
    since: Instant,
    session: u64,
    block_port: u16,
    at: Instant,
    rtt: Option<Duration>,
    pending_ping: Option<(u64, Instant)>,
    verified: Option<(Id, Instant)>,
    ticket: Option<Ticket>,
    probing: bool,
    failures: u32,
    retry: Instant,
    moved: Option<Moved>,
}

/// A new session needs a matching PONG before it can replace a live entry.
struct Moved {
    origin: Origin,
    session: u64,
    block_port: u16,
    seq: u64,
    at: Instant,
}

impl Seen {
    fn new(origin: Origin, session: u64, block_port: u16) -> Self {
        let now = Instant::now();
        Self {
            origin,
            heard: matches!(origin, Origin::Lan).then_some(now),
            since: now,
            session,
            block_port,
            at: now,
            rtt: None,
            pending_ping: None,
            verified: None,
            ticket: None,
            probing: false,
            failures: 0,
            retry: now,
            moved: None,
        }
    }

    fn ping(&mut self, socket: &UdpSocket, addr: SocketAddr, token: u64) {
        let seq = rand::random::<u64>();
        self.pending_ping = Some((seq, Instant::now()));
        let mut ping = format!("{MAGIC} PING {token:016x} {seq}");
        if let Some(ticket) = &self.ticket {
            if self.verified.is_some_and(|(_, at)| at.elapsed() >= RESEAL) {
                ping += &format!(" {}", hex::encode(ticket.name));
            }
        }
        let _ = socket.send_to(ping.as_bytes(), addr);
    }

    fn id(&self) -> Option<Id> {
        self.verified.filter(|(_, at)| at.elapsed() < PROOF_LIFETIME).map(|(id, _)| id)
    }

    fn present(&self) -> bool {
        present(self.at.elapsed(), self.heard.map(|t| t.elapsed()), self.id().is_some())
    }

    fn ping_due(&self) -> bool {
        // Seeds introduce only peers that answered recently, so theirs keep the short interval.
        let heard = self.heard.filter(|_| matches!(self.origin, Origin::Lan));
        let proof = self.verified.map(|(_, at)| at.elapsed());
        ping_due(self.at.elapsed(), heard.map(|t| t.elapsed()), proof, self.pending_ping.is_some())
    }

    /// Time since any sign of the peer.
    fn age(&self) -> Duration {
        self.heard.map_or(self.at, |t| t.max(self.at)).elapsed()
    }
}

type Peers = Arc<Mutex<HashMap<SocketAddr, Seen>>>;

pub struct Discovery {
    pub(crate) internet: Option<internet::Internet>,
    pub(crate) population: Arc<population::Population>,
    lan: bool,
    pub(crate) identity: Arc<Identity>,
    peers: Peers,
    unicast: UdpSocket,
    announcer: Option<thread::Thread>,
    workers: Vec<thread::JoinHandle<()>>,
    lifetime: Arc<Mutex<Option<Arc<()>>>>,
    profile: std::path::PathBuf,
    find_rate: Mutex<find::Rate>,
}

enum Message<'a> {
    Join { id: u64, block_port: u16, nonce: u64 },
    Peers { id: u64, block_port: u16, nonce: u64, contacts: Vec<(SocketAddr, u64, u16)> },
    Find { id: u64, question: find::Question },
    Here { id: u64, block_port: u16, tag: &'a str },
    Hello { id: u64, block_port: u16 },
    Ping { id: u64, seq: u64, ticket: Option<TicketName> },
    Pong { id: u64, seq: u64, seal: Option<Seal> },
    Sync { kind: SyncKind, id: u64, topic: &'a str, seq: u64, head: &'a str },
}

#[derive(Clone)]
struct Probes {
    queue: mpsc::SyncSender<Probe>,
    busy: Arc<Mutex<HashMap<IpAddr, usize>>>,
}
impl Probes {
    fn identify(&self, addr: SocketAddr, session: u64, port: u16) -> bool {
        let mut busy = self.busy.lock().unwrap();
        let n = busy.get(&addr.ip()).copied().unwrap_or(0);
        if n >= PROBES_PER_HOST && !addr.ip().is_loopback() {
            return false;
        }
        let sent = self.queue.try_send(Probe::Identity { addr, session, port }).is_ok();
        if sent {
            busy.insert(addr.ip(), n + 1);
        }
        sent
    }
    fn finished(busy: &Mutex<HashMap<IpAddr, usize>>, ip: IpAddr) {
        let mut busy = busy.lock().unwrap();
        if let Some(n) = busy.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                busy.remove(&ip);
            }
        }
    }
}

enum Probe {
    Identity { addr: SocketAddr, session: u64, port: u16 },
    Population { peer: Endpoint, epoch: u64 },
}

impl Discovery {
    #[cfg(test)]
    pub fn start(server: &Server, hooks: SyncHooks) -> std::io::Result<Self> {
        Self::configured(server, hooks, DiscoveryConfig::default())
    }

    pub fn configured(server: &Server, hooks: SyncHooks, mut config: DiscoveryConfig) -> std::io::Result<Self> {
        let profile = server.files.base().to_owned();
        let protected = crate::connection::load(&profile)?.restricted();
        if !protected {
            config.validate()?;
        } else {
            config.no_lan = true;
            config.seed_port = 0;
            config.bootstrap.clear();
        }
        let identity = server.identity.clone();
        let block_port = server.port;
        let peers: Peers = Arc::default();
        let listener = if config.no_lan {
            None
        } else {
            match open_listener() {
                Ok(s) => Some(s),
                Err(_) if config.seed_port != 0 || !config.bootstrap.is_empty() || config.internet() => {
                    config.no_lan = true;
                    None
                }
                Err(e) => return Err(e),
            }
        };
        let lan = !config.no_lan;
        let joiner = listener.as_ref().map(UdpSocket::try_clone).transpose()?;
        let unicast =
            if protected { UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))? } else { open_unicast(config.seed_port, lan)? };
        let internet = internet::Internet::start(server, hooks.clone(), &config)?;
        let seeds = Arc::new(Seeds::new(config, block_port));
        let lifetime = Arc::new(());
        let newcomer = Arc::new(AtomicBool::new(false));
        let (probes, jobs) = mpsc::sync_channel::<Probe>(PROBE_QUEUE);
        let population = Arc::new(population::Population::new(probes.clone()));
        let probes = Probes { queue: probes, busy: Arc::default() };
        let jobs = Arc::new(Mutex::new(jobs));
        if protected {
            return Ok(Self {
                internet,
                population,
                lan: false,
                identity,
                peers,
                unicast,
                announcer: None,
                workers: vec![],
                profile,
                lifetime: Arc::default(),
                find_rate: Default::default(),
            });
        }
        let mut workers = vec![];
        for _ in 0..PROBE_WORKERS {
            // Drop the last sender so workers can exit.
            let busy = probes.busy.clone();
            let files = server.files.clone();
            let (jobs, peers, alive) = (jobs.clone(), peers.clone(), Arc::downgrade(&lifetime));
            let (seeds, socket, identity) = (seeds.clone(), unicast.try_clone()?, identity.clone());
            workers.push(spawn("nova-identify", move || {
                while alive.strong_count() > 0 {
                    let Ok(probe) = jobs.lock().unwrap().recv() else { break };
                    let (addr, session, port) = match probe {
                        Probe::Identity { addr, session, port } => (addr, session, port),
                        Probe::Population { peer, epoch } => {
                            population::poll(&files, peer, epoch);
                            continue;
                        }
                    };
                    let endpoint = SocketAddr::new(addr.ip(), port);
                    let met = net::meet(&files, endpoint, session);
                    Probes::finished(&busy, addr.ip());
                    let mut map = peers.lock().unwrap();
                    if let Some(seen) = map.get_mut(&addr).filter(|s| s.session == session && s.block_port == port) {
                        seen.probing = false;
                        if let Some((id, ticket)) = met {
                            seen.verified = Some((id, Instant::now()));
                            seen.ticket = ticket;
                            seen.failures = 0;
                            seeds.reply(&map, &socket, addr, identity.token());
                        } else {
                            seen.failures += 1;
                            seen.retry = Instant::now() + probe_retry(seen.failures);
                        }
                    }
                }
            })?);
        }
        if let Some(listener) = listener {
            let responder = find::Responder::start(server, unicast.try_clone()?)?;
            workers.push(spawn("nova-discovery-listen", {
                let (socket, identity, peers, hooks) =
                    (unicast.try_clone()?, identity.clone(), peers.clone(), hooks.clone());
                let (alive, newcomer) = (Arc::downgrade(&lifetime), newcomer.clone());
                move || listen_loop(listener, socket, identity, peers, hooks, alive, responder, newcomer)
            })?);
        }
        workers.push(spawn("nova-discovery-unicast", {
            let seeds = seeds.clone();
            let (socket, identity, peers, hooks) =
                (unicast.try_clone()?, identity.clone(), peers.clone(), hooks.clone());
            let alive = Arc::downgrade(&lifetime);
            move || unicast_loop(socket, identity, peers, hooks, probes, alive, seeds)
        })?);
        // A CLI may change the profile while the desktop is running.
        let slots = server.slots.clone();
        let guard_profile = profile.clone();
        let presence = Arc::new(Mutex::new(Some(lifetime.clone())));
        let watch = Arc::downgrade(&presence);
        spawn("nova-route", move || {
            while let Some(shared) = watch.upgrade() {
                if !crate::connection::load(&guard_profile).is_ok_and(|r| !r.restricted()) {
                    shared.lock().unwrap().take();
                    slots.close();
                    break;
                }
                drop(shared);
                thread::sleep(Duration::from_millis(250));
            }
        })?;
        let announcer = spawn("nova-discovery-announce", {
            let population = population.clone();
            let (socket, identity, peers) = (unicast.try_clone()?, identity.clone(), peers.clone());
            let alive = Arc::downgrade(&lifetime);
            let profile = server.files.base().to_owned();
            move || announce_loop(socket, joiner, identity, peers, hooks, alive, seeds, population, profile, newcomer)
        })?;
        let announcer_thread = announcer.thread().clone();
        workers.push(announcer);
        Ok(Self {
            workers,
            internet,
            population,
            lan,
            identity,
            peers,
            unicast,
            announcer: Some(announcer_thread),
            lifetime: presence,
            profile,
            find_rate: Default::default(),
        })
    }

    pub(crate) fn route_changed(&self, restricted: bool) {
        if restricted {
            self.lifetime.lock().unwrap().take();
        }
        self.forget_peers();
    }

    pub(crate) fn retrying(&self) -> bool {
        self.internet.as_ref().is_some_and(|i| i.retrying())
    }

    pub(crate) fn running(&self) -> bool {
        (self.lifetime.lock().unwrap().is_none() || self.workers.iter().all(|w| !w.is_finished()))
            && self.internet.as_ref().is_none_or(|i| i.running())
    }

    pub fn forget_peers(&self) {
        if let Some(internet) = &self.internet {
            internet.reset();
        }
        self.peers.lock().unwrap().clear();
        self.announce_now();
    }

    pub fn announce_now(&self) {
        if let Some(announcer) = &self.announcer {
            announcer.unpark();
        }
    }

    pub fn peer_id(&self) -> String {
        hex::encode(self.identity.id())
    }

    // Prefer the persistent listener for a shared peer ID.
    fn live(&self) -> Vec<Live> {
        let own = self.identity.id();
        let mut map = self.peers.lock().unwrap();
        map.retain(|_, seen| seen.present());
        let mut list = map
            .iter()
            .filter_map(|(&addr, s)| {
                let id = s.id()?;
                let peer = Live { id, addr, block_port: s.block_port, age: s.age(), rtt: s.rtt };
                (id != own).then_some((peer, s.since))
            })
            .collect::<Vec<_>>();
        drop(map);
        list.sort_unstable_by_key(|(p, since)| (p.age > HELLO_LAPSE, *since));
        let mut unique = HashSet::new();
        list.into_iter().map(|(p, _)| p).filter(|p| unique.insert(p.id)).collect()
    }

    pub(crate) fn other_libp2p_peers(&self) -> usize {
        self.internet.as_ref().map_or(0, internet::Internet::other_peer_count)
    }

    pub fn peers(&self) -> Vec<Peer> {
        let mut list = self
            .live()
            .into_iter()
            .map(|p| Peer {
                bridge: None,
                id: hex::encode(p.id),
                addr: p.addr.to_string(),
                client: "Nova".into(),
                block_port: p.block_port,
                last_seen_secs: p.age.as_secs(),
                rtt_ms: p.rtt.map(|d| d.as_secs_f64() * 1000.0),
                download_rate: 0,
                upload_rate: 0,
            })
            .collect::<Vec<_>>();
        if let Some(internet) = &self.internet {
            let mut seen: HashSet<_> = list.iter().map(|p| p.id.clone()).collect();
            list.extend(internet.peers().into_iter().filter(|p| seen.insert(p.id.clone())));
        }
        list.sort_by(|a, b| a.last_seen_secs.cmp(&b.last_seen_secs).then(a.id.cmp(&b.id)));
        list
    }

    /// Whether somebody is there and the first check of who it is still runs.
    pub(crate) fn meeting(&self) -> bool {
        self.peers.lock().unwrap().values().any(|s| s.present() && s.id().is_none() && s.failures == 0)
    }

    pub fn block_addrs(&self) -> Vec<Endpoint> {
        let mut live = self.live();
        live.sort_by_key(|p| p.rtt.unwrap_or(Duration::MAX));
        let mut peers: Vec<_> = live
            .into_iter()
            .map(|p| Endpoint { internet: false, addr: SocketAddr::new(p.addr.ip(), p.block_port), id: Some(p.id) })
            .collect();
        if let Some(internet) = &self.internet {
            let mut seen: HashSet<_> = peers.iter().filter_map(|p| p.id).collect();
            peers.extend(internet.endpoints().into_iter().filter(|p| p.id.is_some_and(|id| seen.insert(id))));
        }
        peers
    }

    pub(crate) fn open_stream(&self, peer: Endpoint) -> std::io::Result<libp2p::swarm::Stream> {
        self.internet.as_ref().ok_or(std::io::ErrorKind::NotConnected)?.open(peer)
    }

    /// How many verified peers are here.
    pub(crate) fn company(&self) -> usize {
        self.peers.lock().unwrap().values().filter(|s| s.id().is_some() && s.present()).count()
    }

    pub fn send_have(&self, to: SocketAddr, want: &Want) {
        let msg = format!("{MAGIC} HAVE {:016x} {} {} {}", self.identity.token(), want.topic, want.seq, want.head);
        if self.lifetime.lock().unwrap().is_none()
            || !crate::connection::load(&self.profile).is_ok_and(|r| !r.restricted())
        {
            return;
        }
        let _ = self.unicast.send_to(msg.as_bytes(), to);
    }
}

pub(crate) fn probe_retry(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(6))
}

fn spawn<F: FnOnce() + Send + 'static>(name: &str, f: F) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(f)
}

/// Networks can come and go, so the announcer joins the group again later.
fn open_listener() -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT).into())?;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    let socket = socket.into();
    lan::join(&socket, &lan::interfaces());
    Ok(socket)
}

fn open_unicast(port: u16, lan: bool) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
    if lan {
        socket.set_broadcast(true)?;
        socket.set_multicast_ttl_v4(1)?;
        socket.set_multicast_loop_v4(true)?;
    }
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    Ok(socket)
}

/// The peers of the last tick. A node that joins others, or a network that heals, finds mostly new ones. It then
/// announces everything again, while a large network stays quiet about a single newcomer.
#[derive(Default)]
struct Company(HashSet<Id>);

impl Company {
    fn changed<'a>(&mut self, peers: impl Iterator<Item = &'a Seen>) -> bool {
        let now: HashSet<Id> = peers.filter(|s| s.present()).filter_map(Seen::id).collect();
        let new = now.difference(&self.0).count();
        self.0 = now;
        new > 0 && new * 2 >= self.0.len()
    }
}

#[allow(clippy::too_many_arguments)]
fn announce_loop(
    socket: UdpSocket,
    listener: Option<UdpSocket>,
    identity: Arc<Identity>,
    peers: Peers,
    hooks: SyncHooks,
    alive: std::sync::Weak<()>,
    seeds: Arc<Seeds>,
    population: Arc<population::Population>,
    profile: std::path::PathBuf,
    newcomer: Arc<AtomicBool>,
) {
    use rand::seq::IteratorRandom;
    let block_port = seeds.block_port;
    let mut interfaces = vec![];
    let mut scanned: Option<Instant> = None;
    let mut turn = 0u64;
    let mut repeats = rand::random::<bool>();
    let mut company = Company::default();
    while alive.strong_count() > 0 {
        identity.refresh();
        let token = identity.token();
        let hello = format!("{MAGIC} HELLO {token:016x} {block_port}");
        if let Some(listener) = listener.as_ref().filter(|_| scanned.is_none_or(|t| t.elapsed() >= RESCAN)) {
            let found = lan::interfaces();
            lan::join(listener, &found);
            if found != interfaces {
                turn = 0;
            }
            interfaces = found;
            scanned = Some(Instant::now());
        }
        // Take turns, so that a network blocking one of them still hears the other. Use both at the start and for
        // a newcomer, which may not wait long.
        if newcomer.swap(false, Ordering::Relaxed) {
            turn = 0;
        }
        if turn == 0 || !turn.is_multiple_of(2) {
            lan::multicast(&socket, &interfaces, hello.as_bytes());
        }
        if turn.is_multiple_of(2) {
            lan::broadcast(&socket, &interfaces, hello.as_bytes());
        }
        turn += 1;
        seeds.announce(&socket, token);
        let mut gossip_targets = vec![];
        if seeds.config.seed_port != 0 || !seeds.config.bootstrap.is_empty() {
            let map = peers.lock().unwrap();
            gossip_targets.extend(
                map.iter()
                    .filter(|(_, s)| !matches!(s.origin, Origin::Lan) && s.id().is_some() && s.present())
                    .map(|(&addr, _)| addr)
                    .choose_multiple(&mut rand::thread_rng(), seed::SAMPLE),
            );
        }
        let members = crate::access::private_only(&profile).then(|| {
            let map = peers.lock().unwrap();
            let live = map.iter().filter(|(_, s)| s.id().is_some() && s.present());
            live.map(|(&addr, _)| addr).choose_multiple(&mut rand::thread_rng(), seed::SAMPLE)
        });
        let moved = company.changed(peers.lock().unwrap().values());
        for want in (hooks.wants)(moved) {
            let msg = format!("{MAGIC} WANT {token:016x} {} {} {}", want.topic, want.seq, want.head);
            let members = members.as_ref().filter(|_| want.public);
            if members.is_none() {
                repeats = !repeats;
                if want.urgent || repeats {
                    lan::multicast(&socket, &interfaces, msg.as_bytes());
                }
                if want.urgent || !repeats {
                    lan::broadcast(&socket, &interfaces, msg.as_bytes());
                }
            }
            for target in members.unwrap_or(&gossip_targets) {
                let _ = socket.send_to(msg.as_bytes(), target);
            }
        }
        let mut map = peers.lock().unwrap();
        map.retain(|_, peer| peer.present());
        population.tick(&map, identity.id());
        for (&addr, seen) in map.iter_mut().filter(|(_, seen)| seen.ping_due()) {
            seen.ping(&socket, addr, token);
        }
        drop(map);
        thread::park_timeout(ANNOUNCE_INTERVAL);
    }
}

#[allow(clippy::too_many_arguments)]
fn listen_loop(
    listener: UdpSocket,
    socket: UdpSocket,
    identity: Arc<Identity>,
    peers: Peers,
    hooks: SyncHooks,
    alive: std::sync::Weak<()>,
    responder: find::Responder,
    newcomer: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 512];
    while alive.strong_count() > 0 {
        let Ok((len, addr)) = listener.recv_from(&mut buf) else { continue };
        match parse(&buf[..len]) {
            Some(Message::Find { id, question }) if id != identity.token() => responder.request(addr, question),
            Some(Message::Hello { id, block_port }) if id != identity.token() => {
                let mut map = peers.lock().unwrap();
                let known = map.contains_key(&addr);
                observe(&mut map, &socket, identity.token(), addr, id, block_port, Origin::Lan);
                if !known && map.contains_key(&addr) {
                    newcomer.store(true, Ordering::Relaxed);
                }
            }
            Some(msg @ Message::Sync { .. }) => gossip(&peers, &identity, &hooks, addr, msg, false),
            _ => {}
        }
    }
}

fn observe(
    map: &mut HashMap<SocketAddr, Seen>,
    socket: &UdpSocket,
    own: u64,
    addr: SocketAddr,
    session: u64,
    block_port: u16,
    origin: Origin,
) -> bool {
    if session == own {
        return false;
    }
    if let Some(old) = map.get_mut(&addr).filter(|old| old.session == session && old.block_port == block_port) {
        if matches!(origin, Origin::Lan) {
            old.heard = Some(Instant::now());
        }
        if let Origin::Registered { at, .. } = old.origin {
            if !matches!(origin, Origin::Registered { .. }) || at.elapsed() < Duration::from_secs(1) {
                return false;
            }
        }
        if !matches!(origin, Origin::Lan) {
            old.origin = origin;
        }
        // An answered PING shows that the address is real.
        return old.rtt.is_some() && old.present();
    }
    if let Some(old) = map.get_mut(&addr) {
        if old.session == session && old.id().is_some() && old.present() {
            return false;
        }
        let seq = rand::random::<u64>();
        old.moved = Some(Moved { origin, session, block_port, seq, at: Instant::now() });
        let _ = socket.send_to(format!("{MAGIC} PING {own:016x} {seq}").as_bytes(), addr);
        return false;
    }
    if !make_room(map, addr.ip()) {
        return false;
    }
    let mut seen = Seen::new(origin, session, block_port);
    seen.ping(socket, addr, own);
    map.insert(addr, seen);
    false
}

// Evict stale unverified entries first. A running check would be wasted on an evicted entry, and with slow peers
// the queue takes longer than an entry's grace period.
fn make_room(map: &mut HashMap<SocketAddr, Seen>, ip: IpAddr) -> bool {
    if !ip.is_loopback() && map.keys().filter(|a| a.ip() == ip).count() >= CAP_PER_HOST {
        return false;
    }
    if map.len() < CAP {
        return true;
    }
    let stale = map
        .iter()
        .filter(|(_, s)| s.id().is_none() && !s.probing && s.since.elapsed() > ANNOUNCE_INTERVAL)
        .min_by_key(|(_, s)| s.since)
        .map(|(&addr, _)| addr);
    stale.is_some_and(|addr| map.remove(&addr).is_some())
}

fn answered(seen: &mut Seen, session: u64, seq: u64, seal: Option<Seal>) -> bool {
    if let Some(new) = seen.moved.take_if(|m| m.session == session && m.seq == seq) {
        *seen = Seen::new(new.origin, session, new.block_port);
        seen.rtt = Some(new.at.elapsed());
        return true;
    }
    let Some((_, sent)) = seen.pending_ping.filter(|(expected, _)| seen.session == session && *expected == seq) else {
        return false;
    };
    seen.rtt = Some(sent.elapsed());
    seen.pending_ping = None;
    seen.at = Instant::now();
    // An expired proof takes a new TCP check.
    if let (Some(id), Some(ticket)) = (seen.id(), &seen.ticket) {
        if seal.is_some_and(|s| s == ticket.seal(session, seq)) {
            seen.verified = Some((id, seen.at));
        }
    }
    true
}

fn unicast_loop(
    socket: UdpSocket,
    identity: Arc<Identity>,
    peers: Peers,
    hooks: SyncHooks,
    probes: Probes,
    alive: std::sync::Weak<()>,
    seeds: Arc<Seeds>,
) {
    let mut buf = [0u8; 512];
    while alive.strong_count() > 0 {
        let Ok((len, addr)) = socket.recv_from(&mut buf) else { continue };
        match parse(&buf[..len]) {
            Some(Message::Join { id, block_port, nonce }) if seeds.config.seed_port != 0 => {
                let mut map = peers.lock().unwrap();
                let token = identity.token();
                if observe(
                    &mut map,
                    &socket,
                    token,
                    addr,
                    id,
                    block_port,
                    Origin::Registered { nonce, at: Instant::now() },
                ) {
                    seeds.reply(&map, &socket, addr, token);
                }
            }
            Some(Message::Peers { id, block_port, nonce, contacts }) if seeds.accept(addr, nonce) => {
                let mut map = peers.lock().unwrap();
                let own = identity.token();
                observe(&mut map, &socket, own, addr, id, block_port, Origin::Introduced);
                for (contact, id, port) in contacts {
                    if seed::may_introduce(addr, contact) {
                        observe(&mut map, &socket, own, contact, id, port, Origin::Introduced);
                    }
                }
            }
            Some(Message::Ping { id, seq, ticket }) if id != identity.token() => {
                let mut pong = format!("{MAGIC} PONG {:016x} {seq}", identity.token());
                if let Some(ticket) = ticket {
                    pong += &format!(" {}", hex::encode(identity.seal(ticket, seq)));
                }
                let _ = socket.send_to(pong.as_bytes(), addr);
            }
            Some(Message::Pong { id, seq, seal }) => {
                let mut map = peers.lock().unwrap();
                let Some(seen) = map.get_mut(&addr) else { continue };
                if answered(seen, id, seq, seal)
                    && !seen.probing
                    && Instant::now() >= seen.retry
                    && seen.verified.is_none_or(|(_, at)| at.elapsed() > RECHECK)
                {
                    seen.probing = probes.identify(addr, id, seen.block_port);
                }
            }
            Some(msg @ Message::Sync { .. }) => gossip(&peers, &identity, &hooks, addr, msg, true),
            _ => {}
        }
    }
}

/// `asked` means that the message came to this peer alone.
fn gossip(peers: &Peers, identity: &Identity, hooks: &SyncHooks, from: SocketAddr, message: Message, asked: bool) {
    let Message::Sync { kind, id, topic, seq, head } = message else { return };
    let map = peers.lock().unwrap();
    let seen = map.get(&from).filter(|s| s.session == id && s.present());
    let (port, key) = match seen.and_then(|s| Some((s.block_port, s.id()?))) {
        Some((_, key)) if key == identity.id() => return,
        Some((port, key)) => (port, Some(key)),
        // Behind NAT a peer can reach this one but not be checked.
        None if asked && kind == SyncKind::Want => (0, None),
        None => return,
    };
    drop(map);
    let block_addr = Endpoint { internet: false, addr: SocketAddr::new(from.ip(), port), id: key };
    (hooks.on_message)(SyncEvent {
        kind,
        peer_id: key.map(hex::encode).unwrap_or_default(),
        from,
        block_addr,
        topic: topic.into(),
        seq,
        head: head.into(),
    });
}

fn parse(bytes: &[u8]) -> Option<Message<'_>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut parts = text.split_ascii_whitespace();
    if parts.next()? != MAGIC {
        return None;
    }
    let kind = parts.next()?;
    let id = u64::from_str_radix(parts.next().filter(|id| is_session(id))?, 16).ok()?;
    let message = match kind {
        "JOIN" | "PEERS" => {
            let block_port = parts.next()?.parse().ok().filter(|p| *p != 0)?;
            let nonce = parts.next()?.parse().ok()?;
            if kind == "JOIN" {
                Message::Join { id, block_port, nonce }
            } else {
                let mut contacts = vec![];
                for field in parts.by_ref() {
                    if contacts.len() >= seed::SAMPLE {
                        return None;
                    }
                    contacts.push(seed::contact(field)?);
                }
                Message::Peers { id, block_port, nonce, contacts }
            }
        }
        "FIND" => Message::Find { id, question: find::Question::parse(parts.next()?, parts.next()?, parts.next()?)? },
        "HERE" => Message::Here {
            id,
            block_port: parts.next()?.parse().ok().filter(|p| *p != 0)?,
            tag: parts.next().filter(|s| is_hash(s))?,
        },
        "HELLO" => Message::Hello { id, block_port: parts.next()?.parse().ok().filter(|p| *p != 0)? },
        "PING" => Message::Ping { id, seq: parts.next()?.parse().ok()?, ticket: optional(parts.next())? },
        "PONG" => Message::Pong { id, seq: parts.next()?.parse().ok()?, seal: optional(parts.next())? },
        "WANT" | "HAVE" => Message::Sync {
            kind: if kind == "WANT" { SyncKind::Want } else { SyncKind::Have },
            id,
            topic: parts.next().filter(|h| is_hash(h))?,
            seq: parts.next()?.parse().ok()?,
            head: parts.next().filter(|h| is_hash(h))?,
        },
        _ => return None,
    };
    parts.next().is_none().then_some(message)
}

/// Sixteen bytes in hex, or nothing at all.
fn optional(field: Option<&str>) -> Option<Option<[u8; 16]>> {
    let Some(text) = field else { return Some(None) };
    let mut bytes = [0; 16];
    hex::decode_to_slice(text, &mut bytes).ok()?;
    Some(Some(bytes))
}

fn is_session(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_hash(hex_str: &str) -> bool {
    hex_str.len() == 64 && hex_str.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn parses_valid_messages_only() {
        assert!(matches!(
            parse(b"NOVA3 HELLO 0123456789abcdef 5000"),
            Some(Message::Hello { id: 0x0123456789abcdef, block_port: 5000 })
        ));
        assert!(matches!(parse(b"NOVA3 HELLO 0123456789abcdef 1\n"), Some(Message::Hello { .. })));
        assert!(matches!(parse(b"NOVA3 PING 0123456789abcdef 42"), Some(Message::Ping { seq: 42, .. })));
        assert!(matches!(parse(b"NOVA3 PONG 0123456789abcdef 7"), Some(Message::Pong { seq: 7, seal: None, .. })));
        let sealed = b"NOVA3 PONG 0123456789abcdef 7 000102030405060708090a0b0c0d0e0f";
        assert!(matches!(parse(sealed), Some(Message::Pong { seal: Some([0, 1, ..]), .. })));
        assert!(matches!(
            parse(b"NOVA3 PING 0123456789abcdef 7 000102030405060708090a0b0c0d0e0f"),
            Some(Message::Ping { ticket: Some([.., 15]), .. })
        ));
        assert!(parse(b"NOVA3 PONG 0123456789abcdef 7 0001").is_none());
        assert!(parse(b"NOVA3 PING 0123456789abcdef 7 000102030405060708090a0b0c0d0e0g").is_none());
        let want = format!("NOVA3 WANT 0123456789abcdef {H} 3 {H}");
        assert!(matches!(parse(want.as_bytes()), Some(Message::Sync { kind: SyncKind::Want, seq: 3, .. })));
        let have = format!("NOVA3 HAVE 0123456789abcdef {H} 4 {H}");
        assert!(matches!(parse(have.as_bytes()), Some(Message::Sync { kind: SyncKind::Have, seq: 4, .. })));
        assert!(parse(format!("NOVA3 WANT 0123456789abcdef short 3 {H}").as_bytes()).is_none());
        assert!(parse(format!("NOVA3 WANT 0123456789abcdef {H} x {H}").as_bytes()).is_none());
        assert!(parse(format!("NOVA3 WANT 0123456789abcdef {H} 3").as_bytes()).is_none());
        assert!(parse(b"NOVA3 HELLO 0123456789abcdef").is_none());
        assert!(parse(b"NOVA3 HELLO 0123456789abcdef 70000").is_none());
        assert!(parse(b"NOVA3 HELLO short 1").is_none());
        assert!(parse(b"NOVA3 HELLO 0123456789abcdeg 1").is_none());
        assert!(parse(b"NOVA1 HELLO 0123456789abcdef 1").is_none());
        assert!(parse(b"OTHER HELLO 0123456789abcdef 1").is_none());
        assert!(parse(b"NOVA3 0123456789abcdef").is_none());
        assert!(parse(b"NOVA3 PING 0123456789abcdef").is_none());
        assert!(parse(b"NOVA3 PING 0123456789abcdef x").is_none());
        assert!(parse(b"NOVA3 HELLO 0123456789abcdef 1 extra").is_none());
    }

    fn udp() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    #[test]
    fn forged_hello_cannot_displace_a_verified_peer() {
        let (socket, peer) = (udp(), udp());
        let addr = peer.local_addr().unwrap();
        let mut map = HashMap::new();
        let hello = |map: &mut _, session, port| observe(map, &socket, 1, addr, session, port, Origin::Lan);
        hello(&mut map, 7, 5000);
        assert!(!hello(&mut map, 7, 5000), "nothing shows yet that it is there");
        let seen = map.get_mut(&addr).unwrap();
        let seq = seen.pending_ping.unwrap().0;
        assert!(answered(seen, 7, seq, None));
        seen.verified = Some(([3; 32], Instant::now()));
        assert!(hello(&mut map, 7, 5000));
        for (session, port) in [(8, 5000), (7, 6000), (9, 1)] {
            hello(&mut map, session, port);
            let seen = map.get_mut(&addr).unwrap();
            assert_eq!((seen.id(), seen.session, seen.block_port), (Some([3; 32]), 7, 5000));
            if let Some(seq) = seen.moved.as_ref().map(|m| m.seq) {
                assert!(!answered(seen, 7, seq, None));
                assert!(!answered(seen, session, seq ^ 1, None));
            }
            assert!(seen.id().is_some());
        }
        hello(&mut map, 10, 7000);
        let seen = map.get_mut(&addr).unwrap();
        let seq = seen.moved.as_ref().unwrap().seq;
        assert!(answered(seen, 10, seq, None));
        assert_eq!((seen.id(), seen.session, seen.block_port), (None, 10, 7000));
    }

    #[test]
    fn only_a_sealed_pong_renews_a_proof() {
        let dir = tempfile::tempdir().unwrap();
        let identity = crate::Nova::open(dir.path()).unwrap().serve_direct().unwrap().identity.clone();
        let (socket, peer) = (udp(), udp());
        let addr = peer.local_addr().unwrap();
        let mut seen = Seen::new(Origin::Lan, identity.token(), 80);
        let ask = |seen: &mut Seen| {
            seen.ping(&socket, addr, 1);
            let mut buf = [0; 512];
            let n = peer.recv(&mut buf).unwrap();
            let Some(Message::Ping { seq, ticket, .. }) = parse(&buf[..n]) else { panic!() };
            (seq, ticket)
        };
        seen.ticket = Some(identity.issue_ticket());
        seen.verified = Some((identity.id(), Instant::now()));
        assert!(ask(&mut seen).1.is_none(), "a fresh proof needs no seal");
        let old = Instant::now() - RESEAL - Duration::from_secs(20);
        for forged in [true, false] {
            seen.verified = Some((identity.id(), old));
            let (seq, ticket) = ask(&mut seen);
            let seal = identity.seal(ticket.unwrap(), if forged { seq ^ 1 } else { seq });
            assert!(answered(&mut seen, identity.token(), seq, Some(seal)), "it still shows that the peer is there");
            assert_eq!(seen.verified.unwrap().1 == old, forged);
        }
        // An expired proof takes a new check by TCP.
        seen.verified = Some((identity.id(), Instant::now() - PROOF_LIFETIME));
        let (seq, ticket) = ask(&mut seen);
        assert!(answered(&mut seen, identity.token(), seq, Some(identity.seal(ticket.unwrap(), seq))));
        assert!(seen.id().is_none());
    }

    #[test]
    fn only_a_node_among_mostly_new_peers_starts_over() {
        let peers = |ids: std::ops::Range<u8>| -> Vec<Seen> {
            let verified = |i| Some(([i; 32], Instant::now()));
            ids.map(|i| Seen { verified: verified(i), ..Seen::new(Origin::Lan, 2, 80) }).collect()
        };
        let mut company = Company::default();
        assert!(!company.changed(peers(0..0).iter()));
        assert!(company.changed(peers(0..5).iter()), "it arrived");
        assert!(!company.changed(peers(0..5).iter()));
        assert!(!company.changed(peers(0..7).iter()), "two of seven are new");
        assert!(!company.changed(peers(0..3).iter()), "others left");
        assert!(company.changed(peers(0..7).iter()), "the network healed");
        assert!(!company.changed([Seen::new(Origin::Lan, 2, 80)].iter()), "an unverified peer does not count");
    }

    #[test]
    fn one_host_cannot_fill_the_peer_table_or_the_probe_queue() {
        let socket = udp();
        let mut map = HashMap::new();
        let hostile = Ipv4Addr::new(192, 0, 2, 1);
        for port in 1..=2 * CAP_PER_HOST as u16 {
            observe(&mut map, &socket, 1, (hostile, port).into(), 2, 80, Origin::Lan);
        }
        assert_eq!(map.len(), CAP_PER_HOST);
        for i in map.len()..CAP {
            let ip = Ipv4Addr::new(192, 0, 2 + (i / 256) as u8, (i % 256) as u8);
            map.insert((ip, 9).into(), Seen::new(Origin::Lan, 2, 80));
        }
        let fresh: SocketAddr = (Ipv4Addr::new(198, 51, 100, 1), 9).into();
        observe(&mut map, &socket, 1, fresh, 2, 80, Origin::Lan);
        assert!(!map.contains_key(&fresh), "entries get time to verify");
        let past = Instant::now() - 2 * ANNOUNCE_INTERVAL;
        for seen in map.values_mut() {
            seen.since = past;
            seen.verified = Some(([1; 32], Instant::now()));
        }
        observe(&mut map, &socket, 1, fresh, 2, 80, Origin::Lan);
        assert!(!map.contains_key(&fresh), "verified peers are never displaced");
        let unproven = map.values_mut().next().unwrap();
        unproven.verified = None;
        unproven.probing = true;
        observe(&mut map, &socket, 1, fresh, 2, 80, Origin::Lan);
        assert!(!map.contains_key(&fresh), "a running check is not wasted");
        map.values_mut().find(|s| s.probing).unwrap().probing = false;
        observe(&mut map, &socket, 1, fresh, 2, 80, Origin::Lan);
        assert!(map.contains_key(&fresh) && map.len() == CAP);

        let (queue, _jobs) = mpsc::sync_channel(64);
        let probes = Probes { queue, busy: Arc::default() };
        let sent = (1..=20).filter(|&port| probes.identify((hostile, port).into(), 2, 80)).count();
        assert_eq!(sent, PROBES_PER_HOST);
        assert!(probes.identify(fresh, 2, 80));
        Probes::finished(&probes.busy, hostile.into());
        assert!(probes.identify((hostile, 30).into(), 2, 80));
    }

    #[test]
    fn pings_are_rare_while_a_verified_peer_says_hello() {
        let s = Duration::from_secs;
        let due =
            |answered, heard: Option<u64>, proof: Option<u64>| ping_due(s(answered), heard.map(s), proof.map(s), false);
        assert!(!due(20, Some(2), Some(20)));
        assert!(!due(20, Some(4), Some(20)), "one of multicast and broadcast is enough");
        assert!(due(30, Some(2), Some(30)));
        assert!(due(20, Some(5), Some(20)), "a missing HELLO is followed up");
        assert!(due(2, None, Some(2)), "peers from a seed send no HELLO");
        assert!(due(2, Some(1), None), "an identity check needs a PONG");
        assert!(due(2, Some(1), Some(61)));
        assert!(ping_due(s(2), Some(s(1)), Some(s(2)), true), "an unanswered ping is repeated");
        assert!(present(s(31), Some(s(2)), true));
        assert!(!present(s(31), Some(s(8)), true), "silence ends it as before");
        assert!(!present(s(38), Some(s(0)), true), "forged HELLOs cannot keep a peer");
        assert!(!present(s(8), Some(s(0)), false));
        assert!(present(s(7), None, false) && !present(s(8), None, true));
    }

    #[test]
    fn multicast_round_trip() {
        assert!(!lan::interfaces().is_empty());
        // Hosted runners can have a virtual NIC that rejects multicast.
        let found = [lan::LOOPBACK];
        let (listener, sender) = (open_listener().unwrap(), open_unicast(0, true).unwrap());
        lan::join(&listener, &found); // Joining twice is harmless.
        let marker = format!("OTHER {:032x}", rand::random::<u128>());
        let heard = |n: usize| {
            let (mut buf, mut count, until) = ([0; 512], 0, Instant::now() + Duration::from_secs(5));
            while count < n && Instant::now() < until {
                count += usize::from(listener.recv_from(&mut buf).is_ok_and(|(n, _)| &buf[..n] == marker.as_bytes()));
            }
            count
        };
        assert!(lan::multicast(&sender, &found, marker.as_bytes()));
        assert!(heard(1) >= 1);
    }

    #[test]
    fn two_instances_discover_ping_and_gossip() {
        let heard: Arc<Mutex<Vec<SyncEvent>>> = Arc::default();
        let a_hooks = SyncHooks {
            wants: Arc::new(|_| vec![]),
            on_message: Arc::new({
                let heard = Arc::clone(&heard);
                move |ev| heard.lock().unwrap().push(ev)
            }),
        };
        let b_hooks = SyncHooks {
            wants: Arc::new(|_| vec![Want { topic: H.into(), seq: 1, head: H.into(), public: true, urgent: false }]),
            on_message: Arc::new(|_| {}),
        };
        let da = tempfile::tempdir().unwrap();
        let db = tempfile::tempdir().unwrap();
        let a_server = crate::Nova::open(da.path()).unwrap().serve_direct().unwrap();
        let b_server = crate::Nova::open(db.path()).unwrap().serve_direct().unwrap();
        let a = Discovery::start(&a_server, a_hooks).expect("start a");
        let b = Discovery::start(&b_server, b_hooks).expect("start b");
        assert_ne!(a.peer_id(), b.peer_id());

        let rtt_of = |from: &Discovery, to: &Discovery| {
            from.peers().into_iter().find(|p| p.id == to.peer_id()).and_then(|p| p.rtt_ms)
        };

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let (Some(ab), Some(ba)) = (rtt_of(&a, &b), rtt_of(&b, &a)) {
                assert!((0.0..1000.0).contains(&ab), "unreasonable rtt {ab}");
                assert!((0.0..1000.0).contains(&ba), "unreasonable rtt {ba}");
                break;
            }
            assert!(Instant::now() < deadline, "peers did not discover and ping each other in time");
            thread::sleep(Duration::from_millis(200));
        }

        let b_from_a = a.peers().into_iter().find(|p| p.id == b.peer_id()).unwrap();
        assert_eq!(b_from_a.block_port, b_server.port);
        assert!(a.block_addrs().iter().any(|addr| addr.addr.port() == b_server.port));

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let events = heard.lock().unwrap();
            if let Some(ev) = events.iter().find(|ev| ev.peer_id == b.peer_id()) {
                assert_eq!(ev.kind, SyncKind::Want);
                assert_eq!(ev.topic, H);
                assert_eq!(ev.seq, 1);
                assert_eq!(ev.block_addr.addr.port(), b_server.port);
                break;
            }
            drop(events);
            assert!(Instant::now() < deadline, "a never heard b's WANT");
            thread::sleep(Duration::from_millis(200));
        }

        assert!(a.peers().iter().all(|p| p.id != a.peer_id()));
        assert!(b.peers().iter().all(|p| p.id != b.peer_id()));

        let (gone, left) = (b.peer_id(), Instant::now());
        drop(b);
        while a.peers().iter().any(|p| p.id == gone) {
            assert!(left.elapsed() < PEER_TIMEOUT + 2 * ANNOUNCE_INTERVAL, "a silent peer stayed listed");
            thread::sleep(Duration::from_millis(200));
        }
    }
}
