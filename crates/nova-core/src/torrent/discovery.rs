//! Peer discovery shared by the download, metadata and seed clients.
use super::swarm;
use crate::protocol::err;
use crate::TorrentSettings;
use librqbit::dht::{Dht, DhtBuilder, DhtConfig};
use librqbit_dualstack_sockets::{BindDevice, BindOpts, TcpListener};
use librqbit_utp::{SocketOpts, UtpSocketUdp, UtpSocketUdpOpts};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// All BitTorrent sockets outside the managed client go through the same
/// address selection. Never retry a failed bind on a wildcard address.
pub(super) struct Binding {
    pub addr: SocketAddr,
    device: Option<BindDevice>,
}

impl Binding {
    pub fn new(route: &crate::ConnectionSettings, v4: Option<bool>) -> Result<Self, String> {
        if route.proxy.is_some() {
            return Err("Direct sockets are disabled while using a proxy.".into());
        }
        let Some(adapter) = route.binding(v4).map_err(err)? else {
            let addr = if v4 == Some(true) { "0.0.0.0:0" } else { "[::]:0" };
            return Ok(Self { addr: addr.parse().unwrap(), device: None });
        };
        // The Windows socket library only supports binding to the adapter's
        // specific local address. On Unix additionally pin the interface.
        #[cfg(windows)]
        let device = None;
        #[cfg(not(windows))]
        let device = Some(BindDevice::new_from_name(&adapter.name).map_err(err)?);
        let addr = SocketAddr::new(adapter.ip(), 0);
        if addr.ip().is_unspecified() || addr.ip().is_multicast() {
            return Err("No usable address on the selected interface.".into());
        }
        Ok(Self { addr, device })
    }

    pub fn opts(&self) -> BindOpts<'_> {
        BindOpts {
            device: self.device.as_ref(),
            request_dualstack: self.addr.ip().is_unspecified() && self.addr.is_ipv6(),
            reuseport: false,
        }
    }

    pub fn listen(&self, port: u16) -> Result<TcpListener, String> {
        let mut addr = self.addr;
        addr.set_port(port);
        TcpListener::bind_tcp(addr, self.opts()).or_else(|_| TcpListener::bind_tcp(self.addr, self.opts())).map_err(err)
    }

    pub async fn utp(&self, port: u16, opts: SocketOpts) -> Result<Arc<UtpSocketUdp>, String> {
        let mut addr = self.addr;
        addr.set_port(port);
        UtpSocketUdp::new_udp_with_opts(addr, opts, UtpSocketUdpOpts { bind_device: self.device.as_ref() })
            .await
            .map_err(err)
    }
}

pub(super) fn bootstrap() -> Vec<String> {
    librqbit::dht::DHT_BOOTSTRAP.iter().copied().chain(["router.bittorrent.com:6881"]).map(String::from).collect()
}

pub(super) async fn dht(route: &crate::ConnectionSettings) -> Result<Dht, String> {
    let binding = Binding::new(route, None)?;
    let mut nodes = bootstrap();
    if route.bound() {
        // The library resolves bootstrap strings with the system resolver.
        // Supply only numeric addresses obtained using the VPN's DNS server.
        let lookups = nodes.iter().filter_map(|s| s.rsplit_once(':')).map(|(host, port)| async move {
            let port = port.parse().ok()?;
            tokio::time::timeout(Duration::from_secs(4), route.lookup(host, port)).await.ok()?.ok()
        });
        nodes = futures::future::join_all(lookups)
            .await
            .into_iter()
            .flatten()
            .flatten()
            .filter(|a| a.is_ipv4() == binding.addr.is_ipv4() && swarm::public(*a))
            .map(|a| a.to_string())
            .collect();
        if nodes.is_empty() {
            return Err("Could not reach DHT bootstrap servers using the selected DNS server.".into());
        }
    }
    start_dht(binding, nodes).await
}

async fn start_dht(binding: Binding, nodes: Vec<String>) -> Result<Dht, String> {
    DhtBuilder::with_config(DhtConfig {
        bootstrap_addrs: Some(nodes),
        listen_addr: Some(binding.addr),
        bind_device: binding.device.as_ref(),
        ..Default::default()
    })
    .await
    .map_err(err)
}

/// Keep the routing cache inside the profile. A read-only profile can still use an in-memory DHT.
pub(super) fn persistence(folder: &std::path::Path) -> Option<librqbit::dht::DhtPersistenceConfig> {
    let dir = folder.join("dht");
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&dir).ok()?;
    Some(librqbit::dht::DhtPersistenceConfig {
        config_filename: Some(dir.join("nodes.json")),
        dump_interval: Some(Duration::from_secs(30)),
    })
}

pub(super) fn nodes(dht: &Dht) -> usize {
    let stats = dht.stats();
    stats.routing_table_size + stats.routing_table_size_v6
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Sources {
    pub seen: usize,
    pub connecting: usize,
    pub dht_nodes: Option<usize>,
    pub pex: bool,
    pub local_discovery: bool,
    /// Resolved, permitted tracker endpoints. This does not imply successful replies.
    pub tracker_endpoints: usize,
}

impl Sources {
    pub(super) fn managed(policy: &TorrentSettings, private: bool, trackers: &[String]) -> Self {
        let public = !private && !policy.proxied();
        Self {
            dht_nodes: (public && policy.dht).then_some(0),
            pex: public && policy.pex,
            local_discovery: public && policy.local_discovery && !policy.anonymous,
            tracker_endpoints: if private { trackers.len().min(1) } else { trackers.len() },
            ..Default::default()
        }
    }
}

// A magnet search is a list-only request. Its peer stream goes away before
// the user can start the download. Keep a short, single-use handoff in RAM.
#[derive(Default)]
pub(super) struct Candidates(Vec<Entry>);
struct Entry {
    at: Instant,
    hash: [u8; 20],
    policy: TorrentSettings,
    peers: Vec<SocketAddr>,
}

impl Candidates {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn remember(
        &mut self,
        hash: [u8; 20],
        policy: &TorrentSettings,
        private: bool,
        peers: impl IntoIterator<Item = SocketAddr>,
    ) {
        self.0.retain(|e| e.hash != hash && e.at.elapsed() < Duration::from_secs(300));
        if private {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let peers: Vec<_> =
            peers.into_iter().filter(|&p| swarm::public(p) && !policy.blocked(p) && seen.insert(p)).take(128).collect();
        if peers.is_empty() {
            return;
        }
        if self.0.len() >= 32 {
            self.0.remove(0);
        }
        self.0.push(Entry { at: Instant::now(), hash, policy: policy.clone(), peers });
    }

    pub fn take(&mut self, hash: &[u8], policy: &TorrentSettings) -> Vec<SocketAddr> {
        let Some(i) = self.0.iter().position(|e| e.hash == hash) else { return vec![] };
        let entry = self.0.remove(i);
        if &entry.policy == policy && entry.at.elapsed() < Duration::from_secs(300) {
            entry.peers
        } else {
            vec![]
        }
    }
}

#[test]
fn metadata_peers_are_temporary_filtered_and_never_cross_policies_or_private_swarms() {
    let mut group = Candidates::default();
    let peers = ["8.8.8.8:1", "8.8.8.8:1", "127.0.0.1:3", "9.9.9.9:2"].map(|v| v.parse::<SocketAddr>().unwrap());
    let mut policy = TorrentSettings::default();
    policy.banned.push(peers[3].ip());
    group.remember([1; 20], &policy, false, peers);
    assert!(group.take(&[2; 20], &policy).is_empty());
    assert_eq!(group.take(&[1; 20], &policy), [peers[0]]);
    assert!(group.take(&[1; 20], &policy).is_empty());
    group.remember([1; 20], &policy, true, peers);
    assert!(group.take(&[1; 20], &policy).is_empty());
    group.remember([1; 20], &policy, false, peers);
    policy.dht = false;
    assert!(group.take(&[1; 20], &policy).is_empty());
    group.remember([1; 20], &policy, false, peers);
    group.0[0].at -= Duration::from_secs(301);
    assert!(group.take(&[1; 20], &policy).is_empty());
    let src = Sources::managed(&TorrentSettings::default(), true, &["a".into(), "b".into()]);
    assert!(src.dht_nodes.is_none() && !src.pex && !src.local_discovery && src.tracker_endpoints == 1);
}

#[tokio::test]
async fn dht_uses_only_the_selected_address_and_requires_bound_dns() {
    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    let mut route = crate::ConnectionSettings { bind_ip: Some(ip), ..Default::default() };
    assert!(dht(&route).await.is_err());
    let binding = Binding::new(&route, None).unwrap();
    let dht = start_dht(binding, vec![]).await.unwrap();
    assert_eq!(dht.listen_addr().ip(), ip);
    dht.cancellation_token().cancel();
    route.proxy = Some("127.0.0.1:1080".into());
    assert!(Binding::new(&route, None).is_err());
}
