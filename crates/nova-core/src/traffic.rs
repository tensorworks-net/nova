//! How fast data moves to and from each peer right now.
use crate::entry::Source;
use crate::files::{parse_hash, Hash};
use crate::identity::Id;
use crate::throttle::{Limits, Throttle};
use crate::{Nova, Peer};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Rates are averages over this time, so one late block does not make them jump.
const WINDOW: Duration = Duration::from_secs(3);
const STEP: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Way {
    Down,
    Up,
}

#[derive(Default)]
pub(crate) struct Meter(Mutex<VecDeque<(Instant, u64)>>);

impl Meter {
    pub(crate) fn add(&self, bytes: usize) {
        self.add_at(Instant::now(), bytes as u64);
    }

    fn add_at(&self, now: Instant, bytes: u64) {
        let mut steps = self.0.lock().unwrap();
        while steps.front().is_some_and(|(at, _)| now.duration_since(*at) >= WINDOW) {
            steps.pop_front();
        }
        match steps.back_mut() {
            Some((at, sum)) if now.duration_since(*at) < STEP => *sum += bytes,
            _ => steps.push_back((now, bytes)),
        }
    }

    /// Bytes per second.
    pub(crate) fn rate_at(&self, now: Instant) -> u64 {
        let steps = self.0.lock().unwrap();
        let recent = || steps.iter().filter(|(at, _)| now.saturating_duration_since(*at) < WINDOW);
        let Some((first, _)) = recent().next() else { return 0 };
        // A transfer that just started has not filled the window yet.
        let time = now.saturating_duration_since(*first).max(Duration::from_secs(1));
        (recent().map(|(_, bytes)| bytes).sum::<u64>() as f64 / time.as_secs_f64()) as u64
    }
}

/// The meters of all peers of a profile.
#[derive(Default)]
pub(crate) struct Traffic {
    peers: Mutex<HashMap<(Id, Way), Arc<Meter>>>,
    bridges: Mutex<Vec<std::sync::Weak<BridgePeer>>>,
    items: Mutex<HashMap<(Hash, Id, Way), Arc<Meter>>>,
}

/// Content identifiers for a selected file or folder. Build once per selection.
pub struct PeerScope {
    roots: HashSet<Hash>,
    torrent: Option<Vec<u8>>,
}

pub(crate) struct BridgePeer {
    bridge: &'static str,
    address: String,
    down: Meter,
    root: Option<Hash>,
}

impl BridgePeer {
    pub fn received(&self, n: usize) {
        self.down.add(n);
    }
}

/// Keep untrusted user agents short and on a single line in reports and native controls.
pub(crate) fn client_name(agent: &str) -> Option<String> {
    let name: String = agent.chars().take(80).filter(|c| !c.is_control()).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

impl Peer {
    pub(crate) fn from_bridge(bridge: &'static str, addr: String) -> Self {
        Self {
            bridge: Some(bridge),
            client: "Unknown".into(),
            id: crate::extensions::info(bridge).map_or(bridge, |b| b.name.trim_end_matches(" bridge")).to_owned(),
            addr,
            block_port: 0,
            last_seen_secs: 0,
            rtt_ms: None,
            download_rate: 0,
            upload_rate: 0,
        }
    }
}

impl Traffic {
    // Dropping the connection also drops its registration, including on errors.
    pub fn bridge(&self, bridge: &'static str, address: String, root: Option<Hash>) -> Arc<BridgePeer> {
        let peer = Arc::new(BridgePeer { bridge, address, root, down: Default::default() });
        let mut live = self.bridges.lock().unwrap();
        live.retain(|p| p.strong_count() > 0);
        live.push(Arc::downgrade(&peer));
        peer
    }

    fn bridge_peers(&self, scope: Option<&PeerScope>) -> Vec<Peer> {
        let mut peers = std::collections::BTreeMap::new();
        for p in self.bridges.lock().unwrap().iter().filter_map(std::sync::Weak::upgrade) {
            if scope.is_some_and(|s| !p.root.is_some_and(|root| s.roots.contains(&root))) {
                continue;
            }
            let peer = peers
                .entry((p.bridge, p.address.clone()))
                .or_insert_with(|| Peer::from_bridge(p.bridge, p.address.clone()));
            peer.download_rate += p.down.rate_at(Instant::now());
        }
        peers.into_values().collect()
    }

    pub fn meter(&self, peer: Id, way: Way) -> Arc<Meter> {
        let mut all = self.peers.lock().unwrap();
        if all.len() >= 256 && !all.contains_key(&(peer, way)) {
            let now = Instant::now();
            all.retain(|_, meter| Arc::strong_count(meter) > 1 || meter.rate_at(now) > 0);
        }
        all.entry((peer, way)).or_default().clone()
    }

    // Keep recent traffic even when the user selects a file after the connection started.
    // Limit the number of short-lived meters during large batches of tiny files.
    pub fn item(&self, root: Hash, id: Id, way: Way) -> Arc<Meter> {
        const LIMIT: usize = 16384;
        let mut items = self.items.lock().unwrap();
        let key = (root, id, way);
        if let Some(meter) = items.get(&key) {
            return meter.clone();
        }
        if items.len() >= LIMIT {
            let now = Instant::now();
            items.retain(|_, m| Arc::strong_count(m) > 1 || m.rate_at(now) > 0);
            if items.len() >= LIMIT {
                let mut remove = LIMIT / 4;
                items.retain(|_, m| {
                    if remove == 0 || Arc::strong_count(m) > 1 {
                        return true;
                    }
                    remove -= 1;
                    false
                });
            }
        }
        items.entry(key).or_default().clone()
    }

    fn item_rates(&self, scope: &PeerScope) -> HashMap<Id, (u64, u64)> {
        let now = Instant::now();
        let mut rates = HashMap::new();
        for (&(root, id, way), meter) in self.items.lock().unwrap().iter() {
            if !scope.roots.contains(&root) {
                continue;
            }
            let bytes = meter.rate_at(now);
            if bytes == 0 {
                continue;
            }
            let pair = rates.entry(id).or_insert((0, 0));
            match way {
                Way::Down => pair.0 += bytes,
                Way::Up => pair.1 += bytes,
            }
        }
        rates
    }

    fn rate(&self, peer: Id, way: Way) -> u64 {
        self.peers.lock().unwrap().get(&(peer, way)).map_or(0, |meter| meter.rate_at(Instant::now()))
    }

    fn measure(&self, peers: &mut [Peer]) {
        for p in peers {
            let Some(id) = hex::decode(&p.id).ok().and_then(|id| Id::try_from(id).ok()) else { continue };
            (p.download_rate, p.upload_rate) = (self.rate(id, Way::Down), self.rate(id, Way::Up));
        }
    }
}

/// A limited direction of one connection.
#[derive(Clone, Copy)]
pub(crate) struct Flow<'a> {
    pub limit: &'a Throttle,
    pub meter: &'a Meter,
    pub item: Option<&'a Meter>,
}

impl Flow<'_> {
    pub fn step(&self) -> usize {
        self.limit.step()
    }

    /// Account for bytes that moved. The caller waits for the returned time.
    pub fn spend(&self, bytes: usize) -> Duration {
        self.meter.add(bytes);
        if let Some(item) = self.item {
            item.add(bytes);
        }
        self.limit.spend(bytes)
    }

    /// Account for bytes that must not wait.
    pub fn note(&self, bytes: usize) {
        self.meter.add(bytes);
        if let Some(item) = self.item {
            item.add(bytes);
        }
        self.limit.note(bytes);
    }
}

impl Nova {
    /// Match Nova file ranges, verified torrent pieces, and the corresponding swarm.
    /// Uses the already loaded folder list and only local torrent metadata.
    pub fn peer_scope(&self, hit: &crate::Hit, members: &[crate::FolderFile]) -> PeerScope {
        let node = self.of(&hit.index_id);
        let mut roots = HashSet::new();
        let mut add = |root: Hash| {
            roots.insert(node.files.alias(&root));
        };
        if let Some(root) = hit.file.root.as_deref().and_then(parse_hash) {
            add(root);
        }
        for member in members {
            if let Some(root) = member.root.as_ref().and_then(|r| r.as_slice().try_into().ok()) {
                add(root);
            }
        }
        let source = hit.file.source.as_ref().and_then(|s| Source::from_json(s).ok());
        let torrent = source.as_ref().and_then(Source::torrent);
        if let Some(t) = torrent {
            for (_, (root, _)) in crate::torrent::ledger::held(&self.profile, &t.infohash, t.file) {
                add(root);
            }
            if let Ok((layout, _)) = crate::torrent::fetch_layout(&mut node.files.clone(), &node.files, t) {
                let span = match t.file {
                    Some(n) => layout.interval(n, hit.file.size).ok(),
                    None => Some(0..layout.total),
                };
                if let Some(span) = span {
                    for i in layout.indices(&span) {
                        if let Ok(address) = layout.block(i).address() {
                            add(address);
                        }
                    }
                }
            }
        }
        PeerScope { roots, torrent: torrent.map(|t| t.infohash.to_vec()) }
    }

    /// Only peers moving bytes for this selection in the current measurement window.
    pub fn item_peers(&self, scope: &PeerScope) -> Result<Vec<Peer>, String> {
        let limits = Limits::of(&self.profile);
        let mut rates = limits.traffic.item_rates(scope);
        let mut peers = Vec::new();
        if !rates.is_empty() {
            if let Some(network) = &self.network {
                for mut p in network.discovery.peers() {
                    let Some(id) = parse_hash(&p.id) else { continue };
                    if let Some((down, up)) = rates.remove(&id) {
                        (p.download_rate, p.upload_rate) = (down, up);
                        peers.push(p);
                    }
                }
            }
            // Direct connections can transfer data without appearing in discovery.
            for (id, (download_rate, upload_rate)) in rates {
                peers.push(Peer {
                    id: hex::encode(id),
                    addr: String::new(),
                    client: "Nova".into(),
                    bridge: None,
                    block_port: 0,
                    last_seen_secs: 0,
                    rtt_ms: None,
                    download_rate,
                    upload_rate,
                });
            }
        }
        peers.extend(limits.traffic.bridge_peers(Some(scope)));
        if let Some(hash) = &scope.torrent {
            peers.extend(crate::torrent::activity::connected(&self.profile, Some(hash))?);
        }
        peers.retain(|p| p.download_rate > 0 || p.upload_rate > 0);
        peers.sort_by(|a, b| (&a.id, &a.addr).cmp(&(&b.id, &b.addr)));
        Ok(peers)
    }

    /// Whether the first peers were heard but not checked yet, as happens at first on a line with a long delay.
    pub fn is_meeting_peers(&self) -> bool {
        self.network.as_ref().is_some_and(|n| n.discovery.meeting() && n.discovery.peers().is_empty())
    }

    /// The peers that are online, with what moves to and from each of them.
    pub fn peers(&self) -> Vec<Peer> {
        let mut peers = self.network.as_ref().map(|n| n.discovery.peers()).unwrap_or_default();
        let limits = Limits::of(&self.profile);
        limits.traffic.measure(&mut peers);
        peers.extend(limits.traffic.bridge_peers(None));
        peers.extend(crate::torrent::activity::connected(&self.profile, None).unwrap_or_default());
        peers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_covers_the_last_seconds_only() {
        let (meter, start) = (Meter::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(meter.rate_at(start), 0);
        meter.add_at(start, 1000);
        assert_eq!(meter.rate_at(start), 1000);
        for i in 1..=60 {
            meter.add_at(at(i * 100), 1000);
        }
        let rate = meter.rate_at(at(6000));
        assert!((9_000..=11_500).contains(&rate), "{rate}");
        assert!(meter.0.lock().unwrap().len() <= 16);
        assert_eq!(meter.rate_at(at(9500)), 0);
    }

    #[test]
    fn transfer_peers_match_native_content_in_both_directions() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = Nova::open(tmp.path().join("owner")).unwrap();
        let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
        let album = tmp.path().join("album");
        std::fs::create_dir(&album).unwrap();
        std::fs::write(album.join("first"), vec![7; 64 * 1024]).unwrap();
        std::fs::write(album.join("second"), "other").unwrap();
        let id = owner.create_index("music").unwrap().id;
        owner.add_files(&id, &[album], &Default::default()).unwrap();
        let folder = owner.file(&id, 1).unwrap();
        let members = owner.folder_files(&folder).unwrap();
        let file = |i: usize| crate::Hit { file: folder.file.member(&members[i]), ..folder.clone() };
        let whole = owner.peer_scope(&folder, &members);
        let first = reader.peer_scope(&file(0), &[]);
        let other = owner.peer_scope(&file(1), &[]);
        let server = owner.serve_direct().unwrap();
        reader.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
        let root = parse_hash(file(0).file.root.as_ref().unwrap()).unwrap();
        reader.fetcher().chunk(&root, file(0).file.size, 0).unwrap();
        let down = reader.item_peers(&first).unwrap();
        let up = owner.item_peers(&whole).unwrap();
        assert_eq!((down.len(), up.len()), (1, 1));
        assert!(down[0].download_rate > 0 && down[0].upload_rate == 0);
        assert!(up[0].upload_rate > 0 && up[0].download_rate == 0);
        assert!(owner.item_peers(&other).unwrap().is_empty());
        assert!(reader.item_peers(&other).unwrap().is_empty());
    }

    #[test]
    fn one_peer_can_transfer_different_items_without_mixing_their_rates() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path()).unwrap();
        let limits = Limits::of(tmp.path());
        let traffic = &limits.traffic;
        traffic.item([1; 32], [3; 32], Way::Up).add(512);
        traffic.item([2; 32], [3; 32], Way::Down).add(800);
        traffic.item([1; 32], [4; 32], Way::Down).add_at(Instant::now() - WINDOW, 400);
        let scope = PeerScope { roots: [[1; 32]].into(), torrent: None };
        let peers = node.item_peers(&scope).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!((peers[0].download_rate, peers[0].upload_rate), (0, 512));
    }

    #[test]
    fn every_peer_has_its_own_rates() {
        let traffic = Traffic::default();
        let peer = |n: u8| Peer {
            bridge: None,
            client: "Nova".into(),
            id: hex::encode([n; 32]),
            addr: "10.0.0.1:5".into(),
            block_port: 1,
            last_seen_secs: 0,
            rtt_ms: None,
            download_rate: 0,
            upload_rate: 0,
        };
        let mut peers = [peer(1), peer(2), peer(3)];
        traffic.meter([1; 32], Way::Up).add(700);
        traffic.meter([2; 32], Way::Down).add(500);
        traffic.meter([2; 32], Way::Up).add(800);
        traffic.measure(&mut peers);
        assert_eq!(peers.map(|p| (p.download_rate, p.upload_rate)), [(0, 700), (500, 800), (0, 0)]);
    }
}
