//! Routing hints change probe order only.
use super::*;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

type RouteKey = (Hash, bool, String);
type Hints = VecDeque<(Endpoint, Instant)>;

#[derive(Default)]
pub(crate) struct Routes {
    pub(crate) discovery: std::sync::OnceLock<std::sync::Weak<crate::discovery::Discovery>>,
    hints: Mutex<HashMap<RouteKey, Hints>>,
    pub(super) indexed: Mutex<()>,
    pub(super) placement: Mutex<Placement>,
    outsiders: Mutex<HashMap<Endpoint, Instant>>,
}

impl Routes {
    pub(crate) fn outsider(&self, peer: Endpoint) {
        let mut map = self.outsiders.lock().unwrap();
        if map.len() >= 1024 {
            map.clear();
        }
        map.insert(peer, Instant::now());
    }
    pub(crate) fn is_outsider(&self, peer: &Endpoint) -> bool {
        self.outsiders.lock().unwrap().get(peer).is_some_and(|t| t.elapsed() < Duration::from_secs(20))
    }

    #[cfg(test)]
    pub(crate) fn clear_hints(&self) {
        self.hints.lock().unwrap().clear()
    }
    pub(crate) fn note(&self, version: Hash, content: bool, prefix: &str, peer: Endpoint) {
        let mut map = self.hints.lock().unwrap();
        if map.len() >= 4096 {
            map.retain(|_, list| list.front().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(60)));
            if map.len() >= 4096 {
                map.clear();
            }
        }
        let list = map.entry((version, content, prefix.to_owned())).or_default();
        list.retain(|(p, _)| *p != peer);
        list.push_front((peer, Instant::now()));
        list.truncate(8);
    }

    pub(crate) fn order(
        &self,
        version: Hash,
        content: bool,
        prefix: &str,
        source: Option<Endpoint>,
        peers: &[Endpoint],
    ) -> Vec<Endpoint> {
        let map = self.hints.lock().unwrap();
        let mut result = Vec::new();
        let mut append = |p: Endpoint| {
            if (Some(p) == source || peers.contains(&p)) && !result.contains(&p) {
                result.push(p)
            }
        };
        let hints = |domain, p: &str| {
            map.get(&(version, domain, p.to_owned()))
                .into_iter()
                .flatten()
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(60))
                .map(|(peer, _)| *peer)
        };
        if !prefix.is_empty() {
            hints(content, prefix).for_each(&mut append);
        }
        if let Some(p) = source {
            append(p)
        }
        hints(false, "").for_each(&mut append);
        drop(map);
        let preferred = result.len();
        for &peer in peers {
            if !result[..preferred].contains(&peer) {
                result.push(peer)
            }
        }
        result
    }
}

// Receipts expire and never prove storage.
const LEASE: Duration = Duration::from_secs(630);
const WINDOWS: usize = 4096;
type Holder = [u8; 16];
type Receipts = HashMap<Holder, (u128, Instant)>;

#[derive(Default)]
pub(super) struct Placement {
    windows: HashMap<RouteKey, Receipts>,
    fifo: VecDeque<RouteKey>,
    groups: HashMap<(Hash, bool, u8), Group>,
}

#[derive(Default)]
struct Group {
    slots: HashMap<Holder, (u32, Instant)>,
    expiry: BTreeSet<(Instant, Holder)>,
    free: VecDeque<u32>,
    next: u32,
}

impl Placement {
    pub(super) fn assign(&mut self, key: (Hash, bool, u8), who: Holder) -> Option<Vec<u8>> {
        let depth = key.2;
        if !(1..=6).contains(&depth) {
            return None;
        }
        let full = self.groups.values().map(|g| g.next as usize).sum::<usize>() >= 262144;
        if full || (self.groups.len() >= 64 && !self.groups.contains_key(&key)) {
            self.groups.retain(|_, g| g.expiry.last().is_some_and(|(time, _)| time.elapsed() < LEASE));
            if self.groups.len() >= 64 && !self.groups.contains_key(&key) {
                return None;
            }
        }
        let g = self.groups.entry(key).or_default();
        let now = Instant::now();
        while let Some(&(time, id)) = g.expiry.first() {
            if time.elapsed() < LEASE {
                break;
            }
            g.expiry.pop_first();
            g.free.push_back(g.slots.remove(&id)?.0);
        }
        let slot = if let Some(&(slot, time)) = g.slots.get(&who) {
            g.expiry.remove(&(time, who));
            slot
        } else if let Some(n) = g.free.pop_front() {
            n
        } else {
            if full || g.next >= 65536 {
                return None;
            }
            g.next += 1;
            g.next - 1
        };
        g.slots.insert(who, (slot, now));
        g.expiry.insert((now, who));
        // Spread adjacent leases across first-level branches.
        Some((0..depth).map(|i| ((slot >> (4 * i)) & 15) as u8).collect())
    }

    pub(super) fn record(&mut self, key: RouteKey, who: Holder, positions: &[u8]) {
        if !self.windows.contains_key(&key) {
            if positions.is_empty() {
                return;
            }
            if self.fifo.len() >= WINDOWS {
                self.windows.remove(&self.fifo.pop_front().unwrap());
            }
            self.fifo.push_back(key.clone());
        }
        let claims = self.windows.entry(key).or_default();
        if positions.is_empty() {
            claims.remove(&who);
            return;
        }
        if claims.len() >= 128 && !claims.contains_key(&who) {
            claims.retain(|_, (_, when)| when.elapsed() < LEASE);
            if claims.len() >= 128 {
                return;
            }
        }
        let mask = positions.iter().fold(0u128, |mask, i| mask | (1u128 << i));
        claims.insert(who, (mask, Instant::now()));
    }

    pub(super) fn counts(&mut self, key: RouteKey, who: Holder, len: usize) -> Vec<u8> {
        let mut counts = vec![0; len];
        if let Some(claims) = self.windows.get_mut(&key) {
            claims.retain(|_, (_, when)| when.elapsed() < LEASE);
            for (id, (mask, _)) in claims {
                if *id == who {
                    continue;
                }
                for (i, n) in counts.iter_mut().enumerate() {
                    *n += ((*mask >> i) & 1) as u8;
                }
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_cover_subtrees_and_reuse_a_departed_slot() {
        let mut state = Placement::default();
        let group = ([1; 32], true, 3);
        let mut visits = HashMap::new();
        for i in 0u128..12288 {
            let p = state.assign(group, i.to_be_bytes()).unwrap();
            *visits.entry(p).or_insert(0) += 1;
        }
        assert_eq!(visits.len(), 4096);
        assert!(visits.values().all(|n| *n == 3));
        let path = state.assign(group, [0; 16]).unwrap();
        assert_eq!(path, vec![0, 0, 0]);
        let g = state.groups.get_mut(&group).unwrap();
        let (_, at) = g.slots[&[0; 16]];
        g.expiry.remove(&(at, [0; 16]));
        g.expiry.insert((at - LEASE, [0; 16]));
        assert_eq!(state.assign(group, [255; 16]).unwrap(), path);
        assert!(!state.groups[&group].slots.contains_key(&[0; 16]));
        assert!(state.assign(([1; 32], true, 7), [0; 16]).is_none());
    }

    #[test]
    fn receipts_replace_expire_and_exclude_self() {
        let mut state = Placement::default();
        let key = ([2; 32], true, String::new());
        let a = [1; 16];
        let b = [2; 16];
        state.record(key.clone(), a, &[0, 1, 127]);
        state.record(key.clone(), a, &[0, 127]);
        state.record(key.clone(), b, &[0, 1]);
        assert_eq!(state.counts(key.clone(), a, 128)[127], 0);
        assert_eq!(state.counts(key.clone(), b, 128)[127], 1);
        assert_eq!(&state.counts(key.clone(), [0; 16], 128)[..2], &[2, 1]);
        state.windows.get_mut(&key).unwrap().get_mut(&a).unwrap().1 -= LEASE;
        assert_eq!(state.counts(key.clone(), b, 128), vec![0; 128]);
        state.record(key.clone(), b, &[]);
        assert_eq!(state.counts(key, a, 128), vec![0; 128]);
    }
}
