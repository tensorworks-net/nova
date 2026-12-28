//! How fast data moves to and from each peer right now.
use crate::identity::Id;
use crate::throttle::{Limits, Throttle};
use crate::{Nova, Peer};
use std::collections::{HashMap, VecDeque};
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
pub(crate) struct Traffic(Mutex<HashMap<(Id, Way), Arc<Meter>>>, Mutex<Vec<std::sync::Weak<BridgePeer>>>);

pub(crate) struct BridgePeer {
    bridge: &'static str,
    address: String,
    down: Meter,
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
    pub fn bridge(&self, bridge: &'static str, address: String) -> Arc<BridgePeer> {
        let peer = Arc::new(BridgePeer { bridge, address, down: Default::default() });
        let mut live = self.1.lock().unwrap();
        live.retain(|p| p.strong_count() > 0);
        live.push(Arc::downgrade(&peer));
        peer
    }

    fn bridge_peers(&self) -> Vec<Peer> {
        let mut peers = std::collections::BTreeMap::new();
        for p in self.1.lock().unwrap().iter().filter_map(std::sync::Weak::upgrade) {
            let peer = peers
                .entry((p.bridge, p.address.clone()))
                .or_insert_with(|| Peer::from_bridge(p.bridge, p.address.clone()));
            peer.download_rate += p.down.rate_at(Instant::now());
        }
        peers.into_values().collect()
    }

    pub fn meter(&self, peer: Id, way: Way) -> Arc<Meter> {
        let mut all = self.0.lock().unwrap();
        if all.len() >= 256 && !all.contains_key(&(peer, way)) {
            let now = Instant::now();
            all.retain(|_, meter| Arc::strong_count(meter) > 1 || meter.rate_at(now) > 0);
        }
        all.entry((peer, way)).or_default().clone()
    }

    fn rate(&self, peer: Id, way: Way) -> u64 {
        self.0.lock().unwrap().get(&(peer, way)).map_or(0, |meter| meter.rate_at(Instant::now()))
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
}

impl Flow<'_> {
    pub fn step(&self) -> usize {
        self.limit.step()
    }

    /// Account for bytes that moved. The caller waits for the returned time.
    pub fn spend(&self, bytes: usize) -> Duration {
        self.meter.add(bytes);
        self.limit.spend(bytes)
    }

    /// Account for bytes that must not wait.
    pub fn note(&self, bytes: usize) {
        self.meter.add(bytes);
        self.limit.note(bytes);
    }
}

impl Nova {
    /// Whether the first peers were heard but not checked yet, as happens at first on a line with a long delay.
    pub fn is_meeting_peers(&self) -> bool {
        self.network.as_ref().is_some_and(|n| n.discovery.meeting() && n.discovery.peers().is_empty())
    }

    /// The peers that are online, with what moves to and from each of them.
    pub fn peers(&self) -> Vec<Peer> {
        let mut peers = self.network.as_ref().map(|n| n.discovery.peers()).unwrap_or_default();
        let limits = Limits::of(&self.profile);
        limits.traffic.measure(&mut peers);
        peers.extend(limits.traffic.bridge_peers());
        peers.extend(crate::torrent::activity::connected(&self.profile).unwrap_or_default());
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
