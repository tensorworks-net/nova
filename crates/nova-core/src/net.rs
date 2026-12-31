mod ahead;
mod channel;
mod wire;
use crate::identity::{self, Id, Identity, Role, Ticket, PROOF};
pub(crate) use ahead::SMALL;
use channel::Channel;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
pub(crate) use wire::wait_io;
use wire::Wire;

use crate::compression::{self, Chooser, Taker};
use crate::files::{FetchError, FileStore, Hash, RangeSource, MAX_ENCODED};
use crate::throttle::Limits;
use crate::traffic::{Flow, Meter, Way};

// Block requests carry the fragment offset in the length field.
const BLOCK_FRAGMENT: u64 = u64::MAX - 1;
const PRIVATE_SESSION: u64 = u64::MAX - 2;
const TICKET: u64 = u64::MAX - 3;
const BATCH: u64 = u64::MAX - 4;
/// The codecs that a reader accepts and its pace take the first two bytes of the length field.
const LENGTH: u64 = u64::MAX >> 16;
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const IO_TIMEOUT: Duration = Duration::from_secs(4);
/// On a line that loses many packets, TCP itself pauses for some seconds.
const BULK_STALL: Duration = Duration::from_secs(8);
pub(crate) const MAX_CLIENTS: usize = 64;
const MAX_PER_HOST: usize = 16;
const SPARE_IDLE: Duration = Duration::from_secs(1);
const SHORT_REPLY: usize = 16 * 1024;
/// How much to ask for at once where connections break.
const PIECE: u64 = 128 * 1024;
// The slowest pace of a reply. A peer with an upload limit shares it between its readers, and a slow line is shared
// by the lanes of a download.
const MIN_REPLY_RATE: u64 = 8 * 1024;
// A full send buffer takes a while to drain into a slow line.
const WRITE_STALL: Duration = Duration::from_secs(15);

// Discovered endpoints must match the previously verified peer ID.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Endpoint {
    pub addr: SocketAddr,
    pub id: Option<Id>,
    pub internet: bool,
}

impl From<SocketAddr> for Endpoint {
    fn from(addr: SocketAddr) -> Self {
        Self { addr, id: None, internet: false }
    }
}

impl Endpoint {
    pub(crate) fn pinned(self, files: &FileStore) -> io::Result<Self> {
        if self.id.is_some() {
            return Ok(self);
        }
        Ok(Self { id: Some(connect_for(files, self, None)?.id), ..self })
    }
}

struct Connection {
    channel: Channel,
    token: u64,
    /// The peer that serves.
    id: Id,
}

fn connect_for(files: &FileStore, peer: Endpoint, cancel: Option<&crate::DownloadCancel>) -> io::Result<Connection> {
    let keys = match &files.peering {
        None if !crate::access::private_only(files.base()) => {
            return greet(files, peer, cancel);
        }
        _ if peer.internet => return Err(channel::outsider()),
        Some(key) => vec![(key.clone(), false)],
        None => files
            .realms
            .iter()
            .flat_map(|r| r.list())
            .filter_map(|realm| Some((realm.peering?, true)))
            .collect::<Vec<_>>(),
    };
    if files.routes.is_outsider(&peer) {
        return Err(channel::outsider());
    }
    for (key, public) in keys {
        let Connection { channel, token, id } = greet(files, peer, cancel)?;
        match channel.join(&key, public, cancel) {
            Ok(channel) => return Ok(Connection { channel, token, id }),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (),
            Err(e) => return Err(e),
        }
    }
    files.routes.outsider(peer);
    Err(channel::outsider())
}

/// Connect to a peer. Everything that is sent is encrypted, and both sides prove their IDs.
fn greet(files: &FileStore, peer: Endpoint, cancel: Option<&crate::DownloadCancel>) -> io::Result<Connection> {
    if cancel.is_some_and(crate::DownloadCancel::is_cancelled) {
        return Err(io::Error::other(crate::DOWNLOAD_CANCELLED));
    }
    let discovery = files.routes.discovery.get().and_then(|d| d.upgrade());
    let stream = if peer.internet {
        let discovery = discovery.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        Wire::Internet(Box::new(discovery.open_stream(peer)?))
    } else {
        let route = crate::connection::load(files.base())?;
        let socket = if route.restricted() {
            route.blocking(&peer.addr.ip().to_string(), peer.addr.port(), IO_TIMEOUT)?
        } else {
            TcpStream::connect_timeout(&peer.addr, CONNECT_TIMEOUT)?
        };
        socket.set_nodelay(true)?;
        Wire::Tcp(socket)
    };
    let mut channel = Channel::open(stream, cancel)?;
    let session = channel.id();
    let mut proof = [0; PROOF];
    channel.recv(&mut proof, cancel)?;
    let (token, id) = identity::verify(Role::Server, &session, &proof)?;
    if peer.id.is_some_and(|expected| expected != id) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Peer identity changed"));
    }
    let mine = discovery.map_or_else(|| identity::passing(&session), |d| d.identity.proof(Role::Reader, &session));
    channel.send(&mine, None)?;
    Ok(Connection { channel, token, id })
}

fn reach(files: &FileStore, addr: SocketAddr, session: u64) -> Option<Connection> {
    connect_for(files, addr.into(), None).ok().filter(|found| found.token == session)
}

pub(crate) fn identify(files: &FileStore, addr: SocketAddr, session: u64) -> Option<Id> {
    reach(files, addr, session).map(|found| found.id)
}

/// Identify a peer and get a ticket to recognize its answers by.
pub(crate) fn meet(files: &FileStore, addr: SocketAddr, session: u64) -> Option<(Id, Option<Ticket>)> {
    let mut found = reach(files, addr, session)?;
    Some((found.id, request_ticket(&mut found.channel).ok()))
}

fn request_ticket(channel: &mut Channel) -> io::Result<Ticket> {
    channel.send(&[[0; 32].as_slice(), &TICKET.to_be_bytes(), &[0; 8]].concat(), None)?;
    let mut reply = [0; 4 + Ticket::LEN];
    channel.recv(&mut reply, None)?;
    let (len, ticket) = reply.split_at(4);
    if len != (Ticket::LEN as u32).to_be_bytes() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Ticket::decode(ticket.try_into().unwrap()))
}

/// The connections being served. Once all are taken, a newcomer replaces one of the host with the most.
pub(crate) struct Slots {
    clients: Mutex<Clients>,
    seeds: crate::seeding::Session,
}

#[derive(Default)]
struct Clients {
    next: u64,
    open: HashMap<u64, Client>,
}

struct Client {
    ip: IpAddr,
    stream: Option<TcpStream>,
    /// Since when it has sent no request.
    idle: Option<Instant>,
}

struct Slot {
    slots: Arc<Slots>,
    key: u64,
}

impl Clients {
    fn held(&self, ip: IpAddr) -> usize {
        self.open.values().filter(|c| c.ip == ip).count()
    }

    /// Whoever holds more than the newcomer would gives one up, and then whoever has been idle for a while.
    fn spare(&self, mine: usize) -> Option<u64> {
        let mut held = HashMap::new();
        self.open.values().for_each(|c| *held.entry(c.ip).or_insert(0) += 1);
        let idle = |c: &Client| c.idle.map_or(Duration::ZERO, |t| t.elapsed());
        self.open
            .iter()
            .filter(|(_, c)| held[&c.ip] > mine + 1 || idle(c) > SPARE_IDLE)
            .max_by_key(|(_, c)| (held[&c.ip], idle(c)))
            .map(|(key, _)| *key)
    }
}

impl Slots {
    fn admit(self: &Arc<Self>, ip: IpAddr, stream: Option<&TcpStream>) -> Option<Slot> {
        let mut clients = self.clients.lock().unwrap();
        let mine = clients.held(ip);
        if mine >= MAX_PER_HOST && !ip.is_loopback() {
            return None;
        }
        if clients.open.len() >= MAX_CLIENTS {
            let spare = clients.spare(mine)?;
            if let Some(stream) = clients.open.remove(&spare).and_then(|c| c.stream) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        let key = clients.next;
        clients.next += 1;
        let stream = stream.and_then(|s| s.try_clone().ok());
        clients.open.insert(key, Client { ip, stream, idle: Some(Instant::now()) });
        Some(Slot { slots: self.clone(), key })
    }
}

impl Slots {
    pub(crate) fn checkpoint(&self) {
        self.seeds.checkpoint();
    }

    /// End incoming sessions when changing routes.
    pub(crate) fn close(&self) {
        for client in std::mem::take(&mut self.clients.lock().unwrap().open).into_values() {
            if let Some(stream) = client.stream {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Slot {
    /// Note whether the client waits for a reply. False if it lost its slot.
    fn busy(&self, busy: bool) -> bool {
        let mut clients = self.slots.clients.lock().unwrap();
        let Some(client) = clients.open.get_mut(&self.key) else { return false };
        client.idle = (!busy).then(Instant::now);
        true
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.slots.clients.lock().unwrap().open.remove(&self.key);
    }
}

pub struct Server {
    pub(crate) files: FileStore,
    pub(crate) identity: Arc<Identity>,
    pub(crate) slots: Arc<Slots>,
    _lease: std::fs::File,
    pub port: u16,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) listener: thread::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop_accepting();
        self.slots.checkpoint();
    }
}

impl Server {
    pub(crate) fn stop_accepting(&self) {
        if !self.stopped.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        }
    }

    pub fn start(files: FileStore) -> io::Result<Self> {
        Self::bind(files, false)
    }

    pub fn direct(files: FileStore) -> io::Result<Self> {
        Self::bind(files, true)
    }

    fn bind(files: FileStore, direct: bool) -> io::Result<Self> {
        let ip = if crate::connection::load(files.base())?.restricted() {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let listener = TcpListener::bind((ip, 0))?;
        Self::listen(files, direct, listener)
    }

    pub(crate) fn listen(files: FileStore, direct: bool, listener: TcpListener) -> io::Result<Self> {
        let port = listener.local_addr()?.port();
        let (identity, lease) = Identity::start(files.base()).map_err(io::Error::other)?;
        let seeds = crate::seeding::Session::start(files.base()).map_err(io::Error::other)?;
        seeds.migrate(&files).map_err(io::Error::other)?;
        let slots = Arc::new(Slots { clients: Mutex::default(), seeds });
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let clients = slots.clone();
        let store = files.clone();
        let peer = identity.clone();
        let listener_thread = thread::Builder::new().name("nova-server".into()).spawn(move || loop {
            let accepted = listener.accept();
            if stopped.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let (files, slots) = (&store, &clients);
            let Ok((stream, addr)) = accepted else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            if !crate::connection::load(files.base()).is_ok_and(|r| !r.restricted()) {
                continue;
            }
            let Some(slot) = slots.admit(addr.ip(), Some(&stream)) else { continue };
            let files = files.clone();
            let identity = peer.clone();
            let _ = thread::Builder::new().name("nova-conn".into()).spawn(move || {
                let _ = stream.set_nodelay(true);
                serve_connection(Wire::Tcp(stream), &slot, files, identity, direct)
            });
        })?;
        Ok(Self { files, identity, slots, _lease: lease, port, stopped: stop, listener: listener_thread })
    }
}

// A partial read must not extend the deadline.
fn read_frame(stream: &mut Wire, buf: &mut [u8]) -> io::Result<()> {
    read_frame_for(stream, buf, None)
}

fn read_frame_for(stream: &mut Wire, buf: &mut [u8], cancel: Option<&crate::DownloadCancel>) -> io::Result<()> {
    read_until(stream, buf, cancel, &mut (Instant::now() + IO_TIMEOUT), None)
}

fn read_until(
    stream: &mut Wire,
    mut buf: &mut [u8],
    cancel: Option<&crate::DownloadCancel>,
    deadline: &mut Instant,
    limit: Option<Flow>,
) -> io::Result<()> {
    let patience = if limit.is_some() { BULK_STALL } else { IO_TIMEOUT };
    let mut stalled = Instant::now() + patience;
    while !buf.is_empty() {
        let remaining = stalled.min(*deadline).saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if cancel.is_some_and(crate::DownloadCancel::is_cancelled) {
            return Err(io::Error::other(crate::DOWNLOAD_CANCELLED));
        }
        let wait = if cancel.is_some() { remaining.min(Duration::from_millis(250)) } else { remaining };
        let most = limit.map_or(buf.len(), |l| buf.len().min(l.step()));
        let n = match stream.read(&mut buf[..most], wait) {
            Err(e) if wait < remaining && matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                continue
            }
            // The process was stopped and goes on.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        if let Some(limit) = limit {
            let pause = limit.spend(n);
            thread::sleep(pause);
            *deadline += pause;
        }
        stalled = Instant::now() + patience;
    }
    Ok(())
}

fn write_frame(stream: &mut Wire, data: &[u8], limit: Option<Flow>) -> io::Result<()> {
    write_within(stream, data, IO_TIMEOUT + Duration::from_secs(data.len() as u64 / MIN_REPLY_RATE), limit)
}

fn write_within(stream: &mut Wire, mut data: &[u8], within: Duration, limit: Option<Flow>) -> io::Result<()> {
    let mut deadline = Instant::now() + within;
    while !data.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let most = data.len().min(limit.map_or(64 * 1024, |l| l.step()));
        match stream.write(&data[..most], remaining.min(WRITE_STALL)) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                if let Some(limit) = limit {
                    let pause = limit.spend(n);
                    thread::sleep(pause);
                    deadline += pause;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn serve_internet(
    slots: &Arc<Slots>,
    ip: IpAddr,
    stream: libp2p::swarm::Stream,
    files: FileStore,
    identity: Arc<Identity>,
) {
    let Some(slot) = slots.admit(ip, None) else { return };
    let _ = thread::Builder::new().name("nova-stream".into()).spawn(move || {
        if !crate::access::private_only(files.base()) {
            serve_connection(Wire::Internet(Box::new(stream)), &slot, files, identity, false);
        }
    });
}

fn serve_connection(stream: Wire, slot: &Slot, files: FileStore, identity: Arc<Identity>, direct: bool) {
    let private = matches!(stream, Wire::Tcp(_));
    let Ok(mut channel) = Channel::accept(stream) else { return };
    if direct {
        identity.refresh();
    }
    let session = channel.id();
    let mut proof = [0; PROOF];
    if channel.send(&identity.proof(Role::Server, &session), None).is_err() || channel.recv(&mut proof, None).is_err() {
        return;
    }
    let Ok((_, reader)) = identity::verify(Role::Reader, &session, &proof) else { return };
    let limits = Limits::of(files.base());
    let meter = limits.traffic.meter(reader, Way::Up);
    let mut files = files;
    let mut member = false;
    let mut first = true;
    let mut chooser = Chooser::default();
    loop {
        let mut request = [0u8; 48];
        if !slot.busy(false) || channel.recv(&mut request, None).is_err() || !slot.busy(true) {
            return;
        }
        let root: Hash = request[..32].try_into().expect("32 bytes");
        let start = u64::from_be_bytes(request[32..40].try_into().expect("8 bytes"));
        let len = u64::from_be_bytes(request[40..].try_into().expect("8 bytes")) & LENGTH;
        let (accepted, pace) = (request[40], request[41]);
        if start == PRIVATE_SESSION {
            if !first || !private {
                return;
            }
            let Some(joined) = channel.admit(&files, &root) else { return };
            (channel, files) = joined;
            if slot.slots.seeds.migrate(&files).is_err() {
                return;
            }
            (first, member) = (false, true);
            continue;
        }
        let Ok(settings) = crate::extensions::load(crate::access::profile(files.base())) else { return };
        if !member && settings.private_peers_only {
            return;
        }
        first = false;
        let mut body = vec![];
        if start == u64::MAX || start == BATCH {
            if len == 0 || len > 16384 || (start == BATCH && !len.is_multiple_of(32)) {
                return;
            }
            body.resize(len as usize, 0);
            if channel.recv(&mut body, None).is_err() {
                return;
            }
        }
        let mut transfer = slot.slots.seeds.reply(files.base(), settings.torrent.seeding_limits());
        let plain = |reply| (compression::NONE, reply);
        let mut batch = Vec::new();
        let (codec, reply) = if start == u64::MAX {
            plain(crate::distributed::respond(&files, &root, &body).unwrap_or_default())
        } else if start == BATCH {
            plain(ahead::answer(&files, &body, &mut transfer, &mut batch))
        } else if start == BLOCK_FRAGMENT {
            crate::replication::fragment(files.base(), &root, len, accepted)
                .filter(|(size, _)| transfer.allow_fragment(&root, len, *size))
                .map(|(_, part)| part)
                .unwrap_or_default()
        } else if start == TICKET {
            plain(identity.issue_ticket().encode())
        } else if len == 0 {
            let whole = files
                .whole_payload(&root)
                .ok()
                .flatten()
                .filter(|(origin, (size, _))| transfer.allow(&root, *size, *origin))
                .map(|(_, whole)| whole);
            plain(whole.map_or(vec![], |(size, encoded)| [size.to_be_bytes().as_slice(), &encoded].concat()))
        } else {
            files
                .payload(&root, start, len, accepted)
                .ok()
                .flatten()
                .filter(|(origin, _)| transfer.allow(&root, len, *origin))
                .map(|(_, part)| part)
                .unwrap_or_default()
        };
        let (codec, reply) =
            if codec == compression::NONE && compression::accepts(accepted, compression::ZSTD) && limits.compress() {
                shrink(&mut chooser, &root, reply, pace)
            } else {
                (codec, reply)
            };
        crate::replication::SERVED.fetch_add(reply.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let prefix = (u32::from(codec) << 24 | reply.len() as u32).to_be_bytes();
        // Short answers go ahead of file data, so peers do not take a full queue for a dead peer.
        let item = (!reply.is_empty() && start != BATCH && start != u64::MAX && start != TICKET)
            .then(|| limits.traffic.item(files.alias(&root), reader, Way::Up));
        let up = Flow { limit: limits.up(), meter: &meter, item: item.as_deref() };
        let bulk = reply.len() > SHORT_REPLY;
        if !bulk {
            up.note(reply.len());
        }
        if channel.send(&prefix, None).is_err() || channel.send(&reply, bulk.then_some(up)).is_err() {
            return;
        }
        for (root, bytes) in batch {
            limits.traffic.item(files.alias(&root), reader, Way::Up).add(bytes);
        }
        transfer.sent();
    }
}

/// Compress a reply if that brings it to the reader sooner.
fn shrink(chooser: &mut Chooser, of: &Hash, reply: Vec<u8>, pace: u8) -> crate::replication::Payload {
    if let Some(level) = chooser.choose(of, reply.len(), pace) {
        let begun = Instant::now();
        let packed = compression::pack(&reply, level);
        let len = packed.as_ref().map_or(reply.len(), Vec::len);
        if chooser.packed(level, reply.len(), len, begun.elapsed()) {
            if let Some(packed) = packed {
                return (compression::ZSTD, packed);
            }
        }
    }
    (compression::NONE, reply)
}

/// A connection to a peer.
struct Line {
    id: Id,
    channel: Channel,
    meter: Arc<Meter>,
    taker: Taker,
}

pub struct Fetcher {
    cancel: Option<crate::DownloadCancel>,
    files: FileStore,
    limits: Arc<Limits>,
    peers: Vec<Endpoint>,
    connections: HashMap<Endpoint, Line>,
    route: Option<crate::ConnectionSettings>,
    pub(crate) last_source: Option<Endpoint>,
    /// Peers that broke off or sent damaged data during the last request.
    pub(crate) failed: Vec<Endpoint>,
    pub(crate) asking: crate::lanes::Asking,
    lookup: Option<(Hash, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
    blocked: Option<std::sync::Arc<std::sync::Mutex<HashSet<Endpoint>>>>,
    ahead: ahead::Ahead,
}

impl Fetcher {
    pub fn new(files: FileStore, peers: Vec<Endpoint>) -> Self {
        Self {
            limits: Limits::of(files.base()),
            files,
            peers,
            connections: HashMap::new(),
            route: None,
            last_source: None,
            failed: vec![],
            asking: Default::default(),
            blocked: None,
            lookup: None,
            cancel: None,
            ahead: Default::default(),
        }
    }

    pub(crate) fn cancellable(mut self, cancel: &crate::DownloadCancel) -> Self {
        self.cancel = Some(cancel.clone());
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(crate::DownloadCancel::is_cancelled)
    }

    pub(crate) fn routed(mut self, version: Hash) -> Self {
        if self.files.routes.discovery.get().is_some() {
            self.lookup = Some((version, std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(8))));
        }
        self
    }

    fn find(&self, root: &Hash, start: Option<u64>, count: usize) -> Option<Endpoint> {
        use std::sync::atomic::Ordering::Relaxed;
        let (version, budget) = self.lookup.as_ref()?;
        let discovery = self.files.routes.discovery.get()?.upgrade()?;
        budget.fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1)).ok()?;
        let found = discovery.find(&self.files, version, root, start, &self.peers[..count])?;
        if self.peers.iter().any(|p| p.addr == found.addr && p.id.is_some() && p.id != found.id) {
            return None;
        }
        Some(found)
    }

    fn providers(&self) -> Option<Vec<Endpoint>> {
        if self.files.peering.is_some() {
            return None;
        }
        let (version, _) = self.lookup.as_ref()?;
        let discovery = self.files.routes.discovery.get()?.upgrade()?;
        let internet = discovery.internet.as_ref()?;
        Some(internet.lookup(version, &self.peers, self.cancel.as_ref()))
    }

    pub(crate) fn planned(files: FileStore, peers: Vec<Endpoint>) -> Self {
        Self { blocked: Some(Default::default()), ..Self::new(files, peers) }
    }

    pub(crate) fn lane(&self) -> Self {
        Self {
            lookup: self.lookup.clone(),
            cancel: self.cancel.clone(),
            blocked: self.blocked.clone(),
            ..Self::new(self.files.clone(), self.peers.clone())
        }
    }

    pub(crate) fn alias(&self, version: &Hash) -> Hash {
        self.files.alias(version)
    }

    pub(crate) fn set_sources(&mut self, peers: Vec<Endpoint>) {
        self.peers = peers;
    }

    pub(crate) fn cancel_with(&mut self, cancel: &crate::DownloadCancel) {
        self.cancel = Some(cancel.clone());
    }

    /// Take over a new list of peers. The one that delivered last comes first, and others start at `turn`.
    /// Peers found on the way are kept unless they failed.
    pub(crate) fn replace_sources(
        &mut self,
        peers: &[Endpoint],
        turn: usize,
        last: Option<Endpoint>,
        behind: &HashSet<Endpoint>,
    ) {
        let mut list = peers.to_vec();
        if !list.is_empty() {
            let turn = turn % list.len();
            list.rotate_left(turn);
        }
        list.extend(self.peers.iter().filter(|p| !peers.contains(p) && !behind.contains(p)));
        if let Some(i) = last.and_then(|last| list.iter().position(|p| *p == last)) {
            list[..=i].rotate_right(1);
        }
        self.peers = list;
    }

    pub(crate) fn sources(&self) -> &[Endpoint] {
        &self.peers
    }

    /// Ask these peers last.
    pub(crate) fn defer(&mut self, behind: &HashSet<Endpoint>) {
        self.peers.sort_by_key(|p| behind.contains(p));
    }

    pub(crate) fn without<T>(&mut self, peer: Endpoint, run: impl FnOnce(&mut Self) -> T) -> T {
        let at = self.peers.iter().position(|p| *p == peer);
        if let Some(at) = at {
            self.peers.remove(at);
        }
        let result = run(self);
        if at.is_some() && !self.peers.contains(&peer) {
            self.peers.push(peer);
        }
        result
    }

    pub(crate) fn prefer(&mut self, owners: &[Endpoint]) {
        if !owners.is_empty() && self.peers.first().is_some_and(|p| !owners.contains(p)) {
            self.peers.sort_by_key(|p| !owners.contains(p));
        }
    }

    // Read-only requests can be retried on a fresh connection.
    fn exchange(&mut self, peer: Endpoint, request: Vec<u8>, max: usize) -> io::Result<Vec<u8>> {
        Ok(self.exchange_all(peer, vec![request], max)?.pop().expect("one reply for each request"))
    }

    /// Send some requests at once and read their replies.
    fn exchange_all(&mut self, peer: Endpoint, requests: Vec<Vec<u8>>, max: usize) -> io::Result<Vec<Vec<u8>>> {
        if let Some(blocked) = &self.blocked {
            if blocked.lock().unwrap().contains(&peer) {
                return Err(io::ErrorKind::NotConnected.into());
            }
        }
        let result = self.exchange_live(peer, requests, max);
        if result.is_err() {
            if let Some(blocked) = &self.blocked {
                blocked.lock().unwrap().insert(peer);
            }
        }
        result
    }

    fn exchange_live(&mut self, peer: Endpoint, mut requests: Vec<Vec<u8>>, max: usize) -> io::Result<Vec<Vec<u8>>> {
        #[cfg(test)]
        requests.iter().for_each(|request| crate::scale::record(request));
        let mut send = |line: &mut Line| -> io::Result<Vec<Vec<u8>>> {
            if self.limits.compress() {
                for request in &mut requests {
                    (request[40], request[41]) = (compression::ACCEPTED, line.taker.pace());
                }
            }
            line.channel.send(&requests.concat(), None)?;
            let (mut replies, mut begun, mut taken) = (vec![], None, 0);
            for request in &requests {
                let mut prefix = [0; 4];
                line.channel.recv(&mut prefix, self.cancel.as_ref())?;
                // What came along with the first prefix says nothing about the pace.
                begun = begun.or_else(|| Some((Instant::now(), line.channel.waiting())));
                let [codec, len @ ..] = prefix;
                let len = u32::from_be_bytes([0, len[0], len[1], len[2]]) as usize;
                if len > max {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "Peer sent an oversized reply"));
                }
                let mut reply = vec![0; len];
                let start = u64::from_be_bytes(request[32..40].try_into().unwrap());
                let item = (len != 0 && start != BATCH && start != u64::MAX && start != TICKET).then(|| {
                    let root = request[..32].try_into().unwrap();
                    self.limits.traffic.item(self.files.alias(&root), line.id, Way::Down)
                });
                let limit = Flow { limit: self.limits.down(), meter: &line.meter, item: item.as_deref() };
                line.channel.reply(&mut reply, self.cancel.as_ref(), limit)?;
                taken += len;
                replies.push((codec, reply));
            }
            if let Some((begun, early)) = begun {
                line.taker.received(taken.saturating_sub(early), begun.elapsed());
            }
            let unpack = |(codec, reply)| {
                if codec == compression::NONE {
                    return Ok(reply);
                }
                let begun = Instant::now();
                let reply = compression::unpack(codec, reply, max)?;
                line.taker.unpacked(reply.len(), begun.elapsed());
                Ok(reply)
            };
            replies.into_iter().map(unpack).collect()
        };
        let route = crate::connection::load(self.files.base())?;
        if self.route.as_ref() != Some(&route) {
            self.connections.clear();
            self.route = Some(route);
        }
        if let Some(line) = self.connections.get_mut(&peer) {
            match send(line) {
                Ok(replies) => return Ok(replies),
                Err(e) => {
                    self.connections.remove(&peer);
                    if e.kind() == io::ErrorKind::InvalidData {
                        return Err(e);
                    }
                }
            }
        }
        let found = connect_for(&self.files, peer, self.cancel.as_ref())?;
        let meter = self.limits.traffic.meter(found.id, Way::Down);
        let mut line = Line { id: found.id, channel: found.channel, meter, taker: Taker::default() };
        let replies = send(&mut line)?;
        if self.connections.len() >= 16 {
            if let Some(old) = self.connections.keys().next().copied() {
                self.connections.remove(&old);
            }
        }
        self.connections.insert(peer, line);
        Ok(replies)
    }

    fn request(&mut self, peer: Endpoint, root: &Hash, start: u64, len: u64) -> io::Result<Option<Vec<u8>>> {
        let mut request = Vec::with_capacity(48);
        request.extend_from_slice(root);
        request.extend_from_slice(&start.to_be_bytes());
        request.extend_from_slice(&len.to_be_bytes());
        let limits = self.limits.clone();
        let cancel = self.cancel.clone();
        let turn = limits.down().turn(|| cancel.as_ref().is_some_and(crate::DownloadCancel::is_cancelled));
        let reply = self.exchange(peer, request, MAX_ENCODED + 8)?;
        drop(turn);
        crate::replication::RECEIVED.fetch_add(reply.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok((!reply.is_empty()).then_some(reply))
    }

    pub(crate) fn rpc(&mut self, peer: Endpoint, topic: &Hash, data: &[u8]) -> Result<Vec<u8>, String> {
        if data.is_empty() || data.len() > 16384 {
            return Err("Invalid request size".into());
        }
        let mut req = Vec::from(topic.as_slice());
        req.extend(u64::MAX.to_be_bytes());
        req.extend((data.len() as u64).to_be_bytes());
        req.extend(data);
        let reply = self.exchange(peer, req, 16384).map_err(crate::protocol::err)?;
        if reply.is_empty() {
            return Err("Unavailable or invalid peer response".into());
        }
        Ok(reply)
    }

    pub(crate) fn block(&mut self, root: &Hash) -> Result<Vec<u8>, String> {
        self.last_source = None;
        if let Ok(Some(n)) = self.files.size(root) {
            if n <= crate::files::MAX_WHOLE {
                if let Ok(Some(v)) = self.files.get(root) {
                    if crate::files::hash_bytes(&v) == *root {
                        return Ok(v);
                    }
                }
            }
        }
        if let Some(v) = crate::replication::object(self.files.base(), &hex::encode(root)) {
            if crate::files::hash_bytes(&v) == *root {
                return Ok(v);
            }
        }
        if let Some(v) = self.ahead(root) {
            return Ok(v);
        }
        let mut out = None;
        self.request_peers(root, 0, 0, |data| {
            let Some(header) = data.get(..8) else { return false };
            let size = u64::from_be_bytes(header.try_into().unwrap());
            if size == 0 && data.len() == 8 && crate::files::hash_bytes(&[]) == *root {
                out = Some(vec![])
            } else if size <= crate::files::MAX_WHOLE {
                out = crate::files::verified(root, size, 0, &data[8..]).ok();
            }
            out.is_some()
        });
        out.ok_or_else(|| format!("Missing or damaged object {}", hex::encode(root)))
    }

    pub(crate) fn chunk(&mut self, root: &Hash, size: u64, start: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
        let len = size.checked_sub(start).ok_or("Bad offset")?.min(crate::files::RANGE_BYTES);
        if let Some(kept) = self.kept(root, size, start) {
            return Ok(kept);
        }
        if size <= crate::files::RANGE_BYTES {
            if let Some(bytes) = self.ahead(root).filter(|bytes| bytes.len() as u64 == size) {
                return Ok((crate::files::encoded(&bytes).map_err(crate::protocol::err)?, bytes));
            }
        }
        let mut bytes = None;
        let proof = self
            .request_peers(root, start, len, |p| {
                bytes = crate::files::verified(root, size, start, p).ok();
                bytes.is_some()
            })
            .ok_or_else(|| format!("Missing or damaged range at {start}"))?;
        Ok((proof, bytes.unwrap()))
    }

    /// A whole range that is stored or preserved here, with its proof.
    fn kept(&mut self, root: &Hash, size: u64, start: u64) -> Option<(Vec<u8>, Vec<u8>)> {
        let len = size.checked_sub(start)?.min(crate::files::RANGE_BYTES);
        let proof = self.files.encode_range(root, start, len).ok()??;
        let bytes = crate::files::verified(root, size, start, &proof).ok()?;
        self.failed.clear();
        Some((proof, bytes))
    }

    /// Verified bytes from a start on, with the place of the first. They are the whole range around it if this device
    /// has that or no peer has less.
    pub(crate) fn part(&mut self, root: &Hash, size: u64, start: u64, len: u64) -> Result<(u64, Vec<u8>), String> {
        let len = size.checked_sub(start).ok_or("Bad offset")?.min(len);
        let range = start / crate::files::RANGE_BYTES * crate::files::RANGE_BYTES;
        if let Some((_, bytes)) = self.kept(root, size, range) {
            return Ok((range, bytes));
        }
        let mut bytes = None;
        self.request_peers(root, start, len, |p| {
            bytes = crate::files::verified_part(root, size, start, len, p).ok();
            bytes.is_some()
        });
        if let Some(bytes) = bytes {
            return Ok((start, bytes));
        }
        // Members of a group store whole ranges only.
        self.chunk(root, size, range).map(|(_, bytes)| (range, bytes))
    }

    /// Complete a range whose first bytes are known, in pieces that are verified one by one. If the connection breaks,
    /// the pieces that arrived remain.
    pub(crate) fn pieces(&mut self, root: &Hash, size: u64, start: u64, have: &mut Vec<u8>) -> Result<(), String> {
        if let Some((_, bytes)) = self.kept(root, size, start) {
            *have = bytes;
            return Ok(());
        }
        let end = size.min(start + crate::files::RANGE_BYTES);
        while start + (have.len() as u64) < end {
            let at = start + have.len() as u64;
            let len = PIECE.min(end - at);
            let accept = |p: &[u8]| {
                let piece = crate::files::verified_part(root, size, at, len, p);
                piece.map(|bytes| have.extend(bytes)).is_ok()
            };
            if self.request_peers(root, at, len, accept).is_none() {
                if have.is_empty() && self.failed.is_empty() {
                    // Members of a group store whole ranges only.
                    *have = self.chunk(root, size, start)?.1;
                    return Ok(());
                }
                return Err(format!("Missing or damaged range at {start}"));
            }
        }
        Ok(())
    }

    pub(crate) fn verified_block(&mut self, block: &crate::protocol::Block) -> Result<Vec<u8>, String> {
        let address = block.address()?;
        if !block.supported() {
            return Err("Unsupported block digest".into());
        }
        // Restart at offset zero when changing block sources.
        for attempt in 0..=self.peers.len() {
            if self.cancelled() {
                break;
            }
            let peer = attempt.checked_sub(1).map(|i| self.peers[i]);
            *self.asking.lock().unwrap() = peer;
            if let Some(bytes) = self.block_from(peer, &address, block) {
                self.last_source = peer;
                self.peers[..attempt].rotate_right(usize::from(attempt > 0));
                return Ok(bytes);
            }
        }
        *self.asking.lock().unwrap() = None;
        Err("No verified copy of this block on Nova peers".into())
    }

    fn block_from(
        &mut self,
        peer: Option<Endpoint>,
        address: &Hash,
        block: &crate::protocol::Block,
    ) -> Option<Vec<u8>> {
        use crate::files::RANGE_BYTES;
        let mut bytes = Vec::new();
        for offset in (0..block.size).step_by(RANGE_BYTES as usize) {
            if self.cancelled() {
                return None;
            }
            let part = match peer {
                None => crate::replication::fragment(self.files.base(), address, offset, 0).map(|(_, (_, part))| part),
                Some(p) => self.request(p, address, BLOCK_FRAGMENT, offset).ok().flatten(),
            }?;
            if part.len() as u64 != (block.size - offset).min(RANGE_BYTES) {
                return None;
            }
            bytes.extend(part);
        }
        block.verifies(&bytes).then_some(bytes)
    }

    /// Verify handoffs directly against the designated peer.
    pub(crate) fn confirms(&mut self, peer: Endpoint, item: &crate::protocol::Item) -> bool {
        use crate::protocol::{hash, Item};
        match item {
            Item::Range { root, start, size } => {
                let Ok(root) = hash(root) else { return false };
                let len = (size - start).min(crate::files::RANGE_BYTES);
                self.request(peer, &root, *start, len)
                    .ok()
                    .flatten()
                    .is_some_and(|proof| crate::files::verified(&root, *size, *start, &proof).is_ok())
            }
            Item::Block { block, .. } => {
                block.supported() && block.address().is_ok_and(|h| self.block_from(Some(peer), &h, block).is_some())
            }
            Item::File { .. } => false,
        }
    }

    fn request_peers(
        &mut self,
        root: &Hash,
        start: u64,
        len: u64,
        mut accept: impl FnMut(&[u8]) -> bool,
    ) -> Option<Vec<u8>> {
        self.failed.clear();
        let probe_at = self.peers.len().min(2);
        let mut asked = false;
        let mut i = 0;
        while !self.cancelled() {
            if !asked && i == probe_at {
                asked = true;
                let range = start / crate::files::RANGE_BYTES * crate::files::RANGE_BYTES;
                if let Some(found) = self.find(root, (len != 0).then_some(range), i) {
                    self.peers.retain(|p| p.addr != found.addr);
                    self.peers.insert(i, found);
                }
            }
            if i == self.peers.len() {
                // A light subscriber might have the manifest but no file
                // ranges. Accept further results from the same bounded query.
                let Some(more) = self.providers() else { break };
                self.peers.extend(more);
            }
            let Some(&peer) = self.peers.get(i) else { break };
            i += 1;
            *self.asking.lock().unwrap() = Some(peer);
            match self.request(peer, root, start, len) {
                Ok(Some(reply)) if accept(&reply) => {
                    self.last_source = Some(peer);
                    self.peers[..i].rotate_right(1);
                    return Some(reply);
                }
                Ok(Some(_)) | Err(_) => {
                    self.connections.remove(&peer);
                    if !self.cancelled() {
                        self.failed.push(peer);
                    }
                }
                Ok(None) => {}
            }
        }
        None
    }
}

impl RangeSource for Fetcher {
    fn expect(&mut self, next: Vec<Hash>) {
        self.read_ahead(next.into_iter().map(|hash| (hash, ahead::TYPICAL)));
    }

    fn fetch_range(&mut self, root: &Hash, start: u64, size: u64) -> Result<Vec<u8>, FetchError> {
        self.chunk(root, size, start).map(|(proof, _)| proof).map_err(|_| FetchError::NotFound(*root))
    }

    fn fetch_whole(&mut self, root: &Hash) -> Result<(u64, Vec<u8>), FetchError> {
        if let Some(whole) = self.files.encode_whole(root)? {
            return Ok(whole);
        }
        if let Some(bytes) = self.ahead(root) {
            return Ok((bytes.len() as u64, crate::files::encoded(&bytes)?));
        }
        let reply = self
            .request_peers(root, 0, 0, |r| {
                let Some(b) = r.get(..8) else { return false };
                let n = u64::from_be_bytes(b.try_into().unwrap());
                if n == 0 {
                    return r.len() == 8 && *root == crate::files::hash_bytes(&[]);
                }
                n <= crate::files::MAX_WHOLE && crate::files::verified(root, n, 0, &r[8..]).is_ok()
            })
            .ok_or(FetchError::NotFound(*root))?;
        let size = u64::from_be_bytes(reply[..8].try_into().expect("8 bytes"));
        Ok((size, reply[8..].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn endpoint_rejects_wrong_session_or_changed_key() {
        let profile = tempfile::tempdir().unwrap();
        let node = crate::Nova::open(profile.path()).unwrap();
        let server = node.serve_direct().unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
        let session = server.identity.token();
        let (id, ticket) = meet(&node.files, addr, session).unwrap();
        assert_eq!(identify(&node.files, addr, session), Some(id));
        assert_eq!(id, server.identity.id());
        let ticket = ticket.unwrap();
        assert_eq!(server.identity.seal(ticket.name, 7), ticket.seal(session, 7));
        assert_ne!(server.identity.seal(ticket.name, 8), ticket.seal(session, 7));
        assert_ne!(server.identity.issue_ticket().seal(session, 7), ticket.seal(session, 7));
        assert!(identify(&node.files, addr, session ^ 1).is_none());
        let endpoint = Endpoint { addr, id: Some(id), internet: false };
        let (root, _) = node.files.import_bytes(b"test").unwrap();
        let mut fetcher = Fetcher::new(temp_store("reconnect"), vec![endpoint]);
        assert_eq!(fetcher.block(&root).unwrap(), b"test");
        fetcher.connections[&endpoint].channel.cut();
        assert_eq!(fetcher.block(&root).unwrap(), b"test");
        fetcher.connections[&endpoint].channel.cut();
        node.regenerate_peer_id().unwrap();
        assert!(fetcher.block(&root).is_err(), "reconnect must recheck the expected identity");
        assert_ne!(server.identity.seal(ticket.name, 7), ticket.seal(session, 7), "a new identity ends old tickets");
        assert!(connect_for(&node.files, endpoint, None).is_err());
        assert!(identify(&node.files, addr, session).is_none());
    }

    #[test]
    fn one_host_cannot_take_every_slot_or_stall_a_reply() {
        let dir = tempfile::tempdir().unwrap();
        let slots =
            Arc::new(Slots { clients: Mutex::default(), seeds: crate::seeding::Session::start(dir.path()).unwrap() });
        let host = |n: u8| IpAddr::from([10, 0, 0, n]);
        let held: Vec<_> = (0..MAX_CLIENTS).filter_map(|_| slots.admit(host(1), None)).collect();
        assert_eq!(held.len(), MAX_PER_HOST);
        // Several hosts take the rest, and a newcomer gets one of theirs.
        let more: Vec<_> = (2..=4).flat_map(|n| [n; MAX_PER_HOST]).collect();
        let more: Vec<_> = more.into_iter().filter_map(|n| slots.admit(host(n), None)).collect();
        assert_eq!(held.len() + more.len(), MAX_CLIENTS);
        let new: Vec<_> = (0..4).filter_map(|_| slots.admit(host(9), None)).collect();
        assert_eq!(new.len(), 4);
        assert!(new.iter().all(|s| s.busy(true)), "a newcomer replaced itself");
        assert_eq!(held.iter().chain(&more).filter(|s| !s.busy(true)).count(), 4);
        assert_eq!(slots.clients.lock().unwrap().open.len(), MAX_CLIENTS);
        drop((held, more, new));
        assert!(slots.clients.lock().unwrap().open.is_empty());
        // One slot each: only a client that keeps quiet gives way.
        let crowd: Vec<_> = (0..MAX_CLIENTS).filter_map(|i| slots.admit(host(i as u8), None)).collect();
        assert!(crowd.iter().all(|s| s.busy(true)));
        assert!(slots.admit(host(99), None).is_none());
        crowd[7].busy(false);
        thread::sleep(SPARE_IDLE + Duration::from_millis(50));
        let late = slots.admit(host(99), None);
        assert!(late.is_some() && !crowd[7].busy(false) && crowd[8].busy(true));
        drop((crowd, late));
        let local: Vec<_> = (0..=MAX_CLIENTS).filter_map(|_| slots.admit(Ipv4Addr::LOCALHOST.into(), None)).collect();
        assert_eq!(local.len(), MAX_CLIENTS);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut slow = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (served, _) = listener.accept().unwrap();
        let mut served = Wire::Tcp(served);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reading = done.clone();
        let reader = thread::spawn(move || {
            let mut buf = [0; 32 * 1024];
            while !reading.load(std::sync::atomic::Ordering::Relaxed) && slow.read(&mut buf).is_ok_and(|n| n > 0) {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let big = vec![0; 64 * 1024 * 1024];
        assert!(write_within(&mut served, &big, Duration::from_millis(500), None).is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(served);
        reader.join().unwrap();
    }

    fn temp_store(name: &str) -> FileStore {
        let dir = std::env::temp_dir().join(format!("nova-net-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        FileStore::open(&dir.join("files")).unwrap()
    }

    #[test]
    fn fetches_a_file_from_a_peer_range_by_range() {
        let data: Vec<u8> = (0..2_700_000u32).map(|i| (i % 253) as u8).collect();
        let server_files = temp_store("server");
        let (root, size) = server_files.import_bytes(&data).unwrap();
        let (small, _) = server_files.import_bytes(&[crate::index::MANIFEST, 1, 2]).unwrap();
        let server = Server::start(server_files).unwrap();
        let port = server.port;

        let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let client_files = temp_store("client");
        let mut fetcher =
            Fetcher::new(client_files.clone(), vec![dead.into(), SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into()]);

        let mut last = 0;
        let path = client_files.fetch(&mut fetcher, &root, size, &mut |n| last = n).unwrap();
        assert_eq!(fs::read(path).unwrap(), data);
        assert_eq!(last, size);
        assert_eq!(fetcher.peers[0].addr.port(), port, "do not retry the dead endpoint for every block");
        assert!(client_files.has(&root), "the client can now serve the file itself");

        assert_eq!(client_files.fetch_small(&mut fetcher, &small).unwrap(), vec![crate::index::MANIFEST, 1, 2]);
        assert!(client_files.has(&small));

        let err = client_files.fetch_small(&mut fetcher, &[9u8; 32]).unwrap_err();
        assert!(matches!(err, FetchError::NotFound(_)), "{err}");
        let err = client_files.fetch(&mut fetcher, &[9u8; 32], 5, &mut |_| {}).unwrap_err();
        assert!(matches!(err, FetchError::NotFound(_)), "{err}");
        let other_files = temp_store("client2");
        let mut fetcher = Fetcher::new(other_files.clone(), vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into()]);
        assert!(other_files.fetch(&mut fetcher, &root, size + 1, &mut |_| {}).is_err());
        assert!(matches!(other_files.fetch_small(&mut fetcher, &root).unwrap_err(), FetchError::NotFound(_)));
    }

    #[test]
    fn verifies_a_version_chain_across_the_network() {
        use crate::files::hash_bytes;
        use crate::index::{verify_chain, Manifest};
        use ed25519_dalek::SigningKey;
        use rand::rngs::OsRng;

        let key = SigningKey::generate(&mut OsRng);
        let server_files = temp_store("chain-server");
        let v0 = Manifest::genesis("Chain", &[1u8; 32], 10, &key);
        let (h0, _) = server_files.import_bytes(&v0.encode()).unwrap();
        let v1 = Manifest::next(&v0, &h0, "Chain", &[2u8; 32], 20, &key).unwrap();
        let (h1, _) = server_files.import_bytes(&v1.encode()).unwrap();
        let v2 = Manifest::next(&v1, &h1, "Chain", &[3u8; 32], 30, &key).unwrap();
        let (h2, _) = server_files.import_bytes(&v2.encode()).unwrap();
        assert_eq!(h2, hash_bytes(&v2.encode()));
        let server = Server::start(server_files).unwrap();
        let port = server.port;

        let client_files = temp_store("chain-client");
        let mut fetcher =
            Fetcher::new(client_files.clone(), vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port)).into()]);
        let head = Manifest::decode(&client_files.fetch_small(&mut fetcher, &h2).unwrap()).unwrap();
        let info = verify_chain(&head, &h2, &mut |hash| {
            client_files.fetch_small(&mut fetcher, hash).map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(info.seq, 2);
        assert_eq!(info.index_id, hex::encode(h0), "index id is the genesis manifest hash");
        assert!(client_files.has(&h0) && client_files.has(&h1), "chain manifests were cached locally");
    }
}

#[test]
fn raw_blocks_are_independent_of_providers_and_retry_as_a_whole() {
    use crate::{
        files::{hash_bytes, RANGE_BYTES},
        protocol::Block,
        Nova,
    };
    let tmp = tempfile::tempdir().unwrap();
    let data = vec![17; RANGE_BYTES as usize + 73];
    let block =
        Block { algorithm: "blake3".into(), digest: hash_bytes(&data).to_vec().into(), size: data.len() as u64 };
    let key = format!("p{}", hex::encode(block.address().unwrap()));
    let mut servers = vec![];
    for i in 0..2 {
        let peer = Nova::open(tmp.path().join(i.to_string())).unwrap();
        let path = peer.directory().join("replicas").join("f".repeat(64));
        std::fs::create_dir_all(&path).unwrap();
        let mut bytes = data.clone();
        if i == 0 {
            *bytes.last_mut().unwrap() ^= 1;
        }
        std::fs::write(path.join(&key), bytes).unwrap();
        servers.push(peer.serve_direct().unwrap());
    }
    let mut n = Nova::open(tmp.path().join("client")).unwrap();
    n.set_peers(servers.iter().map(|s| (Ipv4Addr::LOCALHOST, s.port).into()).collect());
    assert_eq!(n.fetcher().verified_block(&block).unwrap(), data);
    n.set_peers(vec![(Ipv4Addr::LOCALHOST, servers[0].port).into()]);
    assert!(n.fetcher().verified_block(&block).is_err());
    assert!(Block { size: crate::protocol::MAX_BLOCK + 1, ..block.clone() }.address().is_err());
    let unknown = Block { algorithm: "future".into(), ..block };
    assert!(unknown.address().is_ok());
    assert!(!unknown.supported());
    assert!(n.fetcher().verified_block(&unknown).is_err());
}

#[cfg(test)]
mod compression_tests;
