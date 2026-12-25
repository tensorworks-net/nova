use super::*;
use crate::{files::FileStore, index::now_secs};
use rand::seq::IteratorRandom;

const WINDOW: u64 = 240;
const INTERVAL: Duration = Duration::from_secs(6);
const QUIET_ROUNDS: u32 = 4;
const M: usize = 1024;
const BYTES: usize = M * 6 / 8;
const SAME: &[u8] = b"=";

#[derive(Clone, Debug, Serialize)]
pub struct PeerEstimate {
    pub active: u64,
    pub window_start: u64,
    pub window_secs: u64,
    pub summaries_received: u64,
}

#[derive(Clone)]
struct Sketch([u8; M]);

impl Sketch {
    fn add(&mut self, id: Id, epoch: u64) {
        let mut h = blake3::Hasher::new();
        h.update(b"nova population v1");
        h.update(&epoch.to_be_bytes());
        h.update(&id);
        let bits = u64::from_be_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        let bucket = bits as usize & (M - 1);
        let rank = ((bits | (M as u64 - 1)).leading_zeros() + 1) as u8;
        self.0[bucket] = self.0[bucket].max(rank);
    }

    fn count(&self) -> u64 {
        let m = M as f64;
        let sum: f64 = self.0.iter().map(|&v| 2f64.powi(-i32::from(v))).sum();
        let estimate = (0.7213 / (1.0 + 1.079 / m)) * m * m / sum;
        let zeros = self.0.iter().filter(|&&r| r == 0).count();
        let n = if estimate <= 2.5 * m && zeros != 0 { m * (m / zeros as f64).ln() } else { estimate };
        n.round() as u64
    }

    fn pack(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BYTES);
        for registers in self.0.as_chunks::<4>().0 {
            let word = registers.iter().fold(0u32, |v, &r| (v << 6) | u32::from(r));
            out.extend_from_slice(&word.to_be_bytes()[1..]);
        }
        out
    }

    fn merge(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() != BYTES {
            return false;
        }
        let mut next = self.clone();
        for (chunk, registers) in bytes.as_chunks::<3>().0.iter().zip(next.0.as_chunks_mut::<4>().0) {
            let mut word = u32::from_be_bytes([0, chunk[0], chunk[1], chunk[2]]);
            for r in registers.iter_mut().rev() {
                let rank = (word & 63) as u8;
                if rank > 55 {
                    return false;
                }
                *r = (*r).max(rank);
                word >>= 6;
            }
        }
        *self = next;
        true
    }
}

struct Window {
    epoch: u64,
    sketch: Sketch,
    received: u64,
    previous: Option<PeerEstimate>,
    last_poll: Option<Instant>,
    matches: u8,
}

impl Window {
    fn new(epoch: u64) -> Self {
        Self { epoch, sketch: Sketch([0; M]), received: 0, previous: None, last_poll: None, matches: 0 }
    }

    fn current(&self) -> PeerEstimate {
        PeerEstimate {
            active: self.sketch.count(),
            window_start: self.epoch * WINDOW,
            window_secs: WINDOW,
            summaries_received: self.received,
        }
    }

    fn rotate(&mut self, epoch: u64) {
        if self.epoch != epoch {
            // Only the display retains the previous epoch.
            let previous = (epoch == self.epoch + 1 && self.received != 0).then(|| self.current());
            *self = Self { previous, last_poll: self.last_poll, ..Self::new(epoch) };
        }
    }
}

pub(crate) struct Population {
    state: Mutex<Option<Box<Window>>>,
    jobs: mpsc::SyncSender<Probe>,
}

impl Population {
    pub(super) fn new(jobs: mpsc::SyncSender<Probe>) -> Self {
        Self { state: Mutex::new(None), jobs }
    }

    pub(crate) fn enable(&self, enabled: bool) {
        let mut guard = self.state.lock().unwrap();
        if enabled != guard.is_some() {
            *guard = enabled.then(|| Box::new(Window::new(now_secs() / WINDOW)));
        }
    }

    pub(super) fn tick(&self, peers: &HashMap<SocketAddr, Seen>, own: Id) {
        let mut guard = self.state.lock().unwrap();
        let Some(state) = guard.as_mut() else { return };
        state.rotate(now_secs() / WINDOW);
        let delay = if state.matches >= 2 { INTERVAL * QUIET_ROUNDS } else { INTERVAL };
        if state.last_poll.is_some_and(|t| t.elapsed() < delay) {
            return;
        }
        state.sketch.add(own, state.epoch);
        let mut rng = rand::thread_rng();
        let peer = peers
            .iter()
            .filter_map(|(addr, seen)| {
                let id = seen.id().filter(|id| *id != own)?;
                state.sketch.add(id, state.epoch);
                Some(Endpoint { internet: false, addr: SocketAddr::new(addr.ip(), seen.block_port), id: Some(id) })
            })
            .choose(&mut rng);
        if let Some(peer) = peer {
            state.last_poll = Some(Instant::now());
            let _ = self.jobs.try_send(Probe::Population { peer, epoch: state.epoch });
        }
    }

    pub(crate) fn summary(&self, epoch: u64, digest: &[u8; 32]) -> Option<Vec<u8>> {
        let guard = self.state.lock().unwrap();
        let state = guard.as_ref()?;
        if epoch != now_secs() / WINDOW || state.epoch != epoch {
            return None;
        }
        Some(if digest == blake3::hash(&state.sketch.0).as_bytes() { SAME.to_vec() } else { state.sketch.pack() })
    }
}

impl Discovery {
    pub(crate) fn peer_estimate(&self) -> Option<PeerEstimate> {
        let mut guard = self.population.state.lock().unwrap();
        let state = guard.as_mut()?;
        let now = now_secs();
        state.rotate(now / WINDOW);
        let mut report = state.current();
        if let Some(prev) = &state.previous {
            if now % WINDOW < WINDOW * 3 / 4 && prev.active > report.active {
                report = prev.clone();
            }
        }
        drop(guard);
        report.active = report.active.max(self.live().len() as u64 + 1);
        Some(report)
    }
}

pub(super) fn poll(files: &FileStore, peer: Endpoint, epoch: u64) {
    let Some(node) = files.routes.discovery.get().and_then(|w| w.upgrade()) else { return };
    let digest = {
        let guard = node.population.state.lock().unwrap();
        let Some(state) = guard.as_ref().filter(|s| s.epoch == epoch && epoch == now_secs() / WINDOW) else { return };
        blake3::hash(&state.sketch.0)
    };
    let Ok(bytes) = crate::distributed::population(files, peer, epoch, digest.as_bytes()) else { return };
    let mut guard = node.population.state.lock().unwrap();
    let Some(state) = guard.as_mut() else { return };
    if state.epoch == epoch && epoch == now_secs() / WINDOW && (bytes == SAME || state.sketch.merge(&bytes)) {
        state.matches = if bytes == SAME { state.matches.saturating_add(1) } else { 0 };
        state.received += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{seq::SliceRandom, Rng, SeedableRng};

    fn id(i: u64) -> Id {
        *blake3::hash(&i.to_be_bytes()).as_bytes()
    }

    #[test]
    fn overlaps_deduplicate_and_invalid_replies_are_atomic() {
        let mut left = Sketch([0; M]);
        let mut right = left.clone();
        let mut all = left.clone();
        assert_eq!(all.count(), 0);
        for i in 0..100_000 {
            all.add(id(i), 1);
            if i < 70_000 {
                left.add(id(i), 1);
            }
            if i >= 30_000 {
                right.add(id(i), 1);
            }
        }
        let mut packet = right.pack();
        assert_eq!(packet.len(), 768);
        assert!(!left.merge(&packet[..767]));
        let saved = left.0;
        packet[767] = 255;
        assert!(!left.merge(&packet));
        assert_eq!(left.0, saved);
        assert!(left.merge(&right.pack()));
        assert!(left.merge(&right.pack()));
        assert_eq!(left.0, all.0);
        assert!(all.count().abs_diff(100_000) < 10_000);
    }

    #[test]
    fn optional_bounded_and_expiring() {
        let (tx, rx) = mpsc::sync_channel(5);
        let p = Population::new(tx);
        let now = Instant::now();
        let addr: SocketAddr = (Ipv4Addr::LOCALHOST, 5000).into();
        let mut peers = HashMap::new();
        for i in 0..3 {
            peers.insert(
                SocketAddr::new(addr.ip(), 5000 + i),
                Seen {
                    verified: match i {
                        0 => None,
                        1 => Some((id(2), now)),
                        _ => Some((id(1), now)),
                    },
                    ..Seen::new(Origin::Lan, 1, 8123)
                },
            );
        }
        p.tick(&peers, id(1));
        assert!(rx.try_recv().is_err());
        p.enable(true);
        for _ in 0..10 {
            p.tick(&peers, id(1));
        }
        let Probe::Population { peer, epoch } = rx.try_recv().unwrap() else { panic!() };
        assert_eq!(peer.id, Some(id(2)));
        assert_eq!(peer.addr.port(), 8123);
        assert!(rx.try_recv().is_err());
        assert!(p.summary(epoch + 10, &[0; 32]).is_none());
        let mut guard = p.state.lock().unwrap();
        let state = guard.as_mut().unwrap();
        // The two share a bucket, and count as one, in one of 1024 windows.
        let mut both = Sketch([0; M]);
        (1..=2).for_each(|n| both.add(id(n), epoch));
        assert_eq!(state.current().active, both.count());
        state.received = 3;
        state.rotate(epoch + 1);
        assert_eq!(state.previous.as_ref().unwrap().active, both.count());
        assert_eq!(state.current().active, 0);
        state.rotate(epoch + 3);
        assert!(state.previous.is_none());
        drop(guard);
        p.enable(false);
        assert!(p.state.lock().unwrap().is_none());
    }

    #[test]
    fn signed_tcp_estimates_without_a_shared_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(seed) = socket.local_addr().unwrap() else { unreachable!() };
        drop(socket);
        let mut a = crate::Nova::open(tmp.path().join("a")).unwrap();
        let mut b = crate::Nova::open(tmp.path().join("b")).unwrap();
        a.connect_with(
            DiscoveryConfig { no_lan: true, seed_port: seed.port(), bootstrap: vec![], ..Default::default() },
            |_| {},
        )
        .unwrap();
        assert!(a.peer_estimate().is_some());
        a.set_peer_estimation(false).unwrap();
        b.connect_with(DiscoveryConfig { no_lan: true, bootstrap: vec![seed], ..Default::default() }, |_| {}).unwrap();
        let endpoint = Endpoint {
            internet: false,
            addr: (Ipv4Addr::LOCALHOST, a.network.as_ref().unwrap()._server.port).into(),
            id: Some(a.network.as_ref().unwrap()._server.identity.id()),
        };
        let ask = |e, epoch, h: &[u8; 32]| crate::distributed::population(&b.files, e, epoch, h);
        let epoch = now_secs() / WINDOW;
        assert!(a.peer_estimate().is_none());
        assert!(ask(endpoint, epoch, &[0; 32]).is_err());
        a.set_peer_estimation(true).unwrap();
        let remote = &a.network.as_ref().unwrap().discovery.population;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let epoch = now_secs() / WINDOW;
            {
                let mut state = remote.state.lock().unwrap();
                let w = state.as_mut().unwrap();
                w.rotate(epoch);
                for i in 0..256 {
                    w.sketch.add(id(i), epoch);
                }
            }
            if b.peer_estimate().is_some_and(|r| r.active > 200 && r.summaries_received > 0) {
                if let Ok(bytes) = ask(endpoint, epoch, &[0; 32]) {
                    let mut remote_copy = Sketch([0; M]);
                    assert!(remote_copy.merge(&bytes));
                    if ask(endpoint, epoch, blake3::hash(&remote_copy.0).as_bytes()).is_ok_and(|reply| reply == SAME) {
                        break;
                    }
                }
            }
            assert!(Instant::now() < deadline, "did not receive a summary");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(b.peers().len(), 1);
        let epoch = now_secs() / WINDOW;
        assert!(ask(Endpoint { id: Some(id(404)), ..endpoint }, epoch, &[0; 32]).is_err());
        a.set_peer_estimation(false).unwrap();
        assert!(ask(endpoint, epoch, &[0; 32]).is_err());
    }

    #[test]
    #[ignore = "simulated 10,000-node gossip using the actual packed summaries"]
    fn convergence() {
        const N: usize = 10_000;
        let mut rng = rand::rngs::StdRng::seed_from_u64(20261221);
        let mut peers = vec![vec![]; N];
        let mut ring: Vec<_> = (0..N).collect();
        for _ in 0..2 {
            loop {
                ring.shuffle(&mut rng);
                if (0..N).all(|i| !peers[ring[i]].contains(&ring[(i + 1) % N])) {
                    break;
                }
            }
            for i in 0..N {
                let (a, b) = (ring[i], ring[(i + 1) % N]);
                peers[a].push(b);
                peers[b].push(a);
            }
        }
        for loss in [0.0, 0.2] {
            let mut states = vec![Sketch([0; M]); N];
            for (i, sketch) in states.iter_mut().enumerate() {
                sketch.add(id(i as u64), 17);
                for j in &peers[i] {
                    sketch.add(id(*j as u64), 17);
                }
            }
            let mut full = 0;
            let mut same = 0;
            let mut matches = vec![0u8; N];
            let mut next = vec![0; N];
            for round in 1..=40 {
                let before = states.clone();
                for (i, s) in states.iter_mut().enumerate() {
                    if round < next[i] {
                        continue;
                    }
                    next[i] = round + if matches[i] >= 2 { QUIET_ROUNDS } else { 1 };
                    let other = peers[i][rng.gen_range(0..4)];
                    if rng.gen_bool(loss) {
                        continue;
                    }
                    if s.0 == before[other].0 {
                        same += 1;
                        matches[i] += 1;
                        if matches[i] >= 2 {
                            next[i] = round + QUIET_ROUNDS;
                        }
                        continue;
                    }
                    matches[i] = 0;
                    next[i] = round + 1;
                    assert!(s.merge(&before[other].pack()));
                    full += 1;
                }
                if round % 10 == 0 {
                    let mut counts = states.iter().map(Sketch::count).collect::<Vec<_>>();
                    counts.sort_unstable();
                    println!(
                        "SCALE {}",
                        serde_json::json!({"loss":loss, "seconds":round*6,
                        "p05":counts[N/20],"median":counts[N/2],"p95":counts[19*N/20],"full":full,"same":same})
                    );
                    if round == 40 {
                        assert!(counts[N / 20] > 9000 && counts[19 * N / 20] < 11000);
                    }
                }
            }
        }
    }
}
