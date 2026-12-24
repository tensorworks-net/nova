//! Public discovery is separate from LAN and keyed realms. The DHT only
//! supplies candidates. A libp2p identity and Nova's signed greeting must agree.
use super::{net, DiscoveryConfig, Endpoint, Identity, Peer, Server, SyncEvent, SyncHooks, SyncKind};
use crate::files::{FileStore, Hash};
use libp2p::{kad::RecordKey, Multiaddr, PeerId, StreamProtocol};
use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

mod bitswap;
mod swarm;
#[cfg(test)]
mod tests;

const NOVA: StreamProtocol = StreamProtocol::new("/nova/blocks/2.0.0");
const MAX_PEERS: usize = 64;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(12);

fn key(index: Option<&Hash>) -> RecordKey {
    // IPFS provider keys are the multihash portion of the CID.
    let mut bytes = [0; 34];
    bytes[..2].copy_from_slice(&[0x1e, 32]);
    let hash = index.copied().unwrap_or_else(|| crate::files::hash_bytes(bitswap::DESCRIPTOR));
    bytes[2..].copy_from_slice(&hash);
    RecordKey::new(&bytes)
}

struct Remote {
    endpoint: Endpoint,
    address: Multiaddr,
    rtt: Option<Duration>,
    seen: Instant,
}

struct Lookup {
    since: Instant,
    started: bool,
    providers: HashSet<PeerId>,
}

#[derive(Default)]
struct Directory {
    control: Option<libp2p_stream::Control>,
    live: HashMap<PeerId, Remote>,
    lookups: HashMap<RecordKey, Lookup>,
    upgrading: HashMap<PeerId, Instant>,
}

#[derive(Default)]
struct Shared {
    directory: Mutex<Directory>,
    changed: Condvar,
    query: Notify,
    reset: Notify,
    stop: CancellationToken,
}

impl Shared {
    fn clear(&self) {
        *self.directory.lock().unwrap() = Directory::default();
        self.changed.notify_all();
    }
}

pub(crate) struct Internet {
    shared: Arc<Shared>,
    profile: std::path::PathBuf,
}

impl Drop for Internet {
    fn drop(&mut self) {
        self.shared.stop.cancel();
    }
}

struct Node {
    files: FileStore,
    identity: Arc<Identity>,
    slots: Arc<net::Slots>,
    hooks: SyncHooks,
    shared: Arc<Shared>,
    seeds: Vec<Multiaddr>,
}

impl Internet {
    pub(super) fn start(server: &Server, hooks: SyncHooks, config: &DiscoveryConfig) -> io::Result<Option<Self>> {
        if !config.internet() || server.files.peering.is_some() {
            return Ok(None);
        }
        #[cfg(test)]
        let seeds = match &config.test_network {
            Some(addr) => vec![addr.clone()],
            None => return Ok(None), // Never join the public network in unit tests.
        };
        #[cfg(not(test))]
        let seeds = swarm::bootstrap();
        let shared = Arc::<Shared>::default();
        let node = Node {
            files: server.files.clone(),
            identity: server.identity.clone(),
            slots: server.slots.clone(),
            hooks,
            shared: shared.clone(),
            seeds,
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        super::spawn("nova-libp2p", move || runtime.block_on(node.run()))?;
        Ok(Some(Self { shared, profile: server.files.base().to_owned() }))
    }

    pub(super) fn reset(&self) {
        self.shared.clear();
        self.shared.reset.notify_one();
    }

    pub(super) fn open(&self, endpoint: Endpoint) -> io::Result<libp2p::swarm::Stream> {
        let (mut control, peer) = {
            let mut directory = self.shared.directory.lock().unwrap();
            let peer = directory
                .live
                .iter()
                .find(|(_, r)| r.endpoint.id == endpoint.id)
                .map(|(peer, _)| *peer)
                .ok_or(io::ErrorKind::NotConnected)?;
            // A successful punch closes the relay. Avoid sending the first
            // request on a circuit that is about to be retired.
            while let Some(since) = directory.upgrading.get(&peer) {
                let wait = Duration::from_secs(2).saturating_sub(since.elapsed());
                if wait.is_zero() {
                    break;
                }
                directory = self.shared.changed.wait_timeout(directory, wait).unwrap().0;
            }
            (directory.control.clone().ok_or(io::ErrorKind::NotConnected)?, peer)
        };
        net::wait_io(Duration::from_secs(5), async { control.open_stream(peer, NOVA).await.map_err(io::Error::other) })
    }

    pub(super) fn peers(&self) -> Vec<Peer> {
        self.shared
            .directory
            .lock()
            .unwrap()
            .live
            .iter()
            .map(|(peer, remote)| Peer {
                id: hex::encode(remote.endpoint.id.unwrap()),
                addr: remote.address.clone().with_p2p(*peer).unwrap_or_else(|a| a).to_string(),
                block_port: 0,
                last_seen_secs: remote.seen.elapsed().as_secs(),
                rtt_ms: remote.rtt.map(|r| r.as_secs_f64() * 1000.0),
                download_rate: 0,
                upload_rate: 0,
            })
            .collect()
    }

    pub(super) fn endpoints(&self) -> Vec<Endpoint> {
        let directory = self.shared.directory.lock().unwrap();
        let mut peers: Vec<_> = directory.live.values().collect();
        peers.sort_by_key(|r| r.rtt.unwrap_or(Duration::MAX));
        peers.into_iter().map(|r| r.endpoint).collect()
    }

    // A cold invite can arrive before bootstrap finishes. Coalesce concurrent
    // requests for the same version, including the lanes of a single download.
    pub(crate) fn lookup(
        &self,
        version: &Hash,
        tried: &[Endpoint],
        cancel: Option<&crate::DownloadCancel>,
    ) -> Vec<Endpoint> {
        if crate::access::private_only(&self.profile) {
            return vec![];
        }
        let target = key(Some(version));
        let mut dir = self.shared.directory.lock().unwrap();
        if dir.lookups.get(&target).is_none_or(|q| q.since.elapsed() > Duration::from_secs(60)) {
            if dir.lookups.len() >= 64 {
                return vec![];
            }
            dir.lookups
                .insert(target.clone(), Lookup { since: Instant::now(), started: false, providers: HashSet::new() });
            self.shared.query.notify_one();
        }
        loop {
            let Some(query) = dir.lookups.get(&target) else { return vec![] };
            let found: Vec<_> = query
                .providers
                .iter()
                .filter_map(|id| dir.live.get(id))
                .map(|r| r.endpoint)
                .filter(|p| !tried.contains(p))
                .collect();
            if !found.is_empty()
                || query.since.elapsed() >= LOOKUP_TIMEOUT
                || cancel.is_some_and(crate::DownloadCancel::is_cancelled)
            {
                return found;
            }
            dir = self.shared.changed.wait_timeout(dir, Duration::from_millis(200)).unwrap().0;
        }
    }
}

impl Node {
    async fn run(self) {
        let shared = &self.shared;
        loop {
            let run = async {
                if !crate::access::private_only(self.files.base()) {
                    if let Err(e) = swarm::run(&self).await {
                        eprintln!("Nova internet discovery unavailable: {e}");
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            };
            tokio::select! {
                _ = shared.stop.cancelled() => break,
                _ = shared.reset.notified() => (),
                _ = run => (),
            }
            shared.clear();
        }
    }

    // Reuse the native Head RPC and the same verified update path as LAN.
    fn poll_heads(&self, work: Vec<(Endpoint, Hash)>) -> tokio::task::JoinHandle<()> {
        let files = self.files.clone();
        let hooks = self.hooks.clone();
        let stop = self.shared.stop.clone();
        tokio::task::spawn_blocking(move || {
            let mut fetch = net::Fetcher::new(files.clone(), vec![]);
            for (peer, dataset) in work {
                if stop.is_cancelled() || crate::access::private_only(files.base()) {
                    break;
                }
                let topic = crate::sync::topic(&hex::encode(dataset));
                let Some(token) = crate::files::parse_hash(&topic) else { continue };
                let Some((seq, head)) = crate::distributed::remote_head(&mut fetch, peer, &token) else { continue };
                (hooks.on_message)(SyncEvent {
                    kind: SyncKind::Have,
                    peer_id: hex::encode(peer.id.unwrap()),
                    from: peer.addr,
                    block_addr: peer,
                    topic,
                    seq,
                    head,
                });
            }
        })
    }
}
