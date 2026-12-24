use super::*;
use crate::identity::{self, Id};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

const PROBE_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservationGroup {
    pub name: String,
    pub domain: String,
    #[serde(default)]
    pub members: Vec<String>,
}

impl PreservationGroup {
    pub(super) fn validate(&self) -> Result<(), String> {
        for label in [&self.name, &self.domain] {
            if label.is_empty() || label.len() > 64 || label.trim() != label || label.chars().any(char::is_control) {
                return Err("Group and failure domain must be nonempty labels of at most 64 bytes".into());
            }
        }
        if self.members.len() > 1024
            || self.members.iter().collect::<HashSet<_>>().len() != self.members.len()
            || self.members.iter().any(|s| !parse_hash(s).is_some_and(|h| hex::encode(h) == *s))
        {
            return Err("Use up to 1024 distinct lowercase peer IDs, including your own".into());
        }
        Ok(())
    }

    fn scope(&self, version: &Hash, target: u16) -> Hash {
        let mut h = blake3::Hasher::new_keyed(version);
        h.update(b"nova preservation group v1");
        h.update(&target.to_be_bytes());
        h.update(&[self.name.len() as u8]);
        h.update(self.name.as_bytes());
        let mut ids = self.members.iter().collect::<Vec<_>>();
        ids.sort_unstable();
        for id in ids {
            h.update(id.as_bytes());
        }
        *h.finalize().as_bytes()
    }

    fn domain_id(&self, scope: &Hash) -> Hash {
        *blake3::keyed_hash(scope, self.domain.as_bytes()).as_bytes()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupHealth {
    pub plan: String,
    pub stable_plan: bool,
    pub members: usize,
    pub domains: usize,
    pub matching_peers: usize,
    pub constrained_peers: usize,
    /// This peer has announced its departure. It may go once `retained_chunks` is zero in a clean pass.
    pub leaving: bool,
    pub leaving_peers: usize,
    pub below_domains: u64,
    pub unavailable: u64,
    pub unchecked: u64,
    pub assigned_chunks: u64,
    pub retained_chunks: u64,
    pub verified_handoffs: u64,
    pub failed_handoffs: u64,
}

pub(crate) fn membership(base: &Path, dataset: &Hash, version: &Hash, tag: &[u8]) -> Result<Vec<u8>, String> {
    let dir = path(base, &hex::encode(dataset))?;
    let s = load(&dir)?;
    let group = s.policy.group.as_ref().ok_or("No group")?;
    let scope = group.scope(version, s.policy.target);
    if s.version != hex::encode(version) || tag != scope {
        return Err("Different preservation group or version".into());
    }
    let mut detail = group.domain_id(&scope).to_vec();
    detail.push(u8::from(s.limited || s.failed > 0) | u8::from(leaving(&dir)) << 1);
    // Keep advertising the last agreed layout during a repeat pass.
    detail.extend(
        s.group.filter(|g| s.checked_at != 0 || g.stable_plan).and_then(|g| parse_hash(&g.plan)).unwrap_or_default(),
    );
    Ok(detail)
}

/// The notice is a file of its own, so another process can leave it during a pass.
pub(super) const LEAVING: &str = "leaving";
pub(super) fn leaving(dir: &Path) -> bool {
    dir.join(LEAVING).exists()
}

struct Member {
    peer: Endpoint,
    domain: Hash,
    constrained: bool,
    leaving: bool,
    plan: Hash,
}

pub(super) struct Plan {
    me: Id,
    domain: Hash,
    members: BTreeMap<Id, Member>,
    /// Members that stay. Placement ignores the others.
    domains: Vec<Vec<Id>>,
    leaving: bool,
    pub fingerprint: Hash,
    stable: bool,
    target: usize,
    /// Open membership cannot establish independent replicas.
    pub closed: bool,
}

/// Choose up to `target` members for a key, visiting domains cyclically. `slot` is the first eight key bytes.
pub fn place<T: Copy>(domains: &[Vec<T>], target: usize, slot: u64) -> Vec<T> {
    let d = domains.len();
    if d == 0 {
        return vec![];
    }
    let width = target.min(d);
    // Independent draws avoid correlating domain and member selection.
    let step = if d > width { width } else { 1 };
    let start = ((slot >> 32) % d as u64) as usize * step % d;
    let column = slot & 0xffff_ffff;
    let goal = target.min(domains.iter().map(Vec::len).sum());
    let mut result = Vec::with_capacity(goal);
    for row in 0..goal {
        for offset in 0..d {
            let domain = &domains[(start + offset) % d];
            if row < domain.len() {
                result.push(domain[((column % domain.len() as u64) as usize + row) % domain.len()]);
            }
            if result.len() == goal {
                return result;
            }
        }
    }
    result
}

impl Plan {
    pub fn discover(
        files: &FileStore,
        peers: &[Endpoint],
        version: &Hash,
        group: &PreservationGroup,
        target: u16,
        leaving: bool,
        previous: Option<&Status>,
    ) -> Result<Self, String> {
        let me = identity::profile_id(crate::access::profile(files.base()))?;
        let allowed = group.members.iter().filter_map(|s| parse_hash(s)).collect::<HashSet<_>>();
        if !allowed.is_empty() && !allowed.contains(&me) {
            return Err(format!("Group roster must include this profile's peer ID {}", hex::encode(me)));
        }
        let scope = group.scope(version, target);
        let domain = group.domain_id(&scope);
        let eligible = |id: &Id| *id != me && (allowed.is_empty() || allowed.contains(id));
        let ask = |fetch: &mut Fetcher, endpoint: &Endpoint| -> Option<(Id, Member)> {
            if endpoint.id.is_some_and(|id| !eligible(&id)) {
                return None;
            }
            let peer = endpoint.pinned(files).ok()?;
            let id = peer.id.filter(eligible)?;
            let reply = distributed::membership(fetch, peer, version, &scope)?;
            if reply.len() != 65 || reply[32] > 3 {
                return None;
            }
            let member = Member {
                peer,
                domain: reply[..32].try_into().unwrap(),
                constrained: reply[32] & 1 != 0,
                leaving: reply[32] & 2 != 0,
                plan: reply[33..].try_into().unwrap(),
            };
            Some((id, member))
        };
        let until = Instant::now() + PROBE_TIME;
        let next = AtomicUsize::new(0);
        let found = Mutex::new(vec![]);
        std::thread::scope(|scope| {
            for _ in 0..peers.len().min(8) {
                scope.spawn(|| {
                    let mut fetch = Fetcher::planned(files.clone(), vec![]);
                    while Instant::now() < until {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(endpoint) = peers.get(i) else { break };
                        if let Some(answer) = ask(&mut fetch, endpoint) {
                            found.lock().unwrap().push((i, answer));
                        }
                    }
                });
            }
        });
        let mut found = found.into_inner().unwrap();
        found.sort_by_key(|(i, _)| *i);
        let mut members = BTreeMap::new();
        for (_, (id, member)) in found {
            members.entry(id).or_insert(member);
        }
        let mut by_domain = BTreeMap::<Hash, Vec<Id>>::new();
        if !leaving {
            by_domain.entry(domain).or_default().push(me);
        }
        for (id, m) in members.iter().filter(|(_, m)| !m.leaving) {
            by_domain.entry(m.domain).or_default().push(*id);
        }
        let mut h = blake3::Hasher::new_keyed(&scope);
        for (domain, ids) in &mut by_domain {
            ids.sort_unstable();
            for id in ids.iter() {
                h.update(domain);
                h.update(id);
            }
        }
        let fingerprint = *h.finalize().as_bytes();
        // Stable IDs prevent reshuffling on each version change.
        let mut domains: Vec<_> = by_domain.into_values().collect();
        domains.sort_by_key(|ids| ids[0]);
        let stable = previous
            .filter(|s| s.checked_at != 0)
            .and_then(|s| s.group.as_ref())
            .is_some_and(|g| parse_hash(&g.plan) == Some(fingerprint));
        Ok(Self {
            me,
            domain,
            members,
            domains,
            leaving,
            fingerprint,
            stable,
            target: target.into(),
            closed: !allowed.is_empty(),
        })
    }

    pub fn health(&self) -> GroupHealth {
        GroupHealth {
            plan: hex::encode(self.fingerprint),
            stable_plan: self.stable,
            members: self.members.len() + 1,
            domains: self.domains.len(),
            matching_peers: self.members.values().filter(|m| m.plan == self.fingerprint).count(),
            constrained_peers: self.members.values().filter(|m| m.constrained).count(),
            leaving: self.leaving,
            leaving_peers: self.members.values().filter(|m| m.leaving).count(),
            ..Default::default()
        }
    }

    pub fn peers(&self) -> impl Iterator<Item = Endpoint> + '_ {
        self.members.values().map(|m| m.peer)
    }

    fn placement(&self, key: &str) -> Vec<Id> {
        place(&self.domains, self.target, u64::from_str_radix(&key[..16], 16).unwrap())
    }

    fn stays(&self, owner: &Endpoint) -> bool {
        owner.id.is_some_and(|id| !self.members[&id].leaving)
    }
    /// Copies that remain after every announced departure.
    pub fn staying(&self, owners: &[Endpoint]) -> usize {
        owners.iter().filter(|p| self.stays(p)).count()
    }
    /// Whether this peer could have to hold the item, before asking anyone who has it.
    pub fn may_hold(&self, key: &str) -> bool {
        !self.leaving && (self.members.values().any(|m| m.constrained) || self.placement(key).contains(&self.me))
    }

    fn coverage(&self, owners: &[Endpoint]) -> (usize, bool) {
        let staying = owners.iter().filter(|p| self.stays(p));
        let domains: HashSet<_> = staying.filter_map(|p| p.id.map(|id| self.members[&id].domain)).collect();
        (domains.len(), !domains.contains(&self.domain))
    }

    pub fn observe(&self, status: &mut Status, owners: &[Endpoint]) {
        let health = status.group.as_mut().unwrap();
        health.unavailable += u64::from(owners.is_empty());
        health.below_domains += u64::from(self.coverage(owners).0 < self.target);
    }

    pub fn stored(&self, status: &mut Status, owners: &[Endpoint]) {
        let health = status.group.as_mut().unwrap();
        health.unavailable -= u64::from(owners.is_empty());
        if self.leaving {
            return;
        }
        status.below_target -= u64::from(self.staying(owners) + 1 == self.target);
        let (count, distinct) = self.coverage(owners);
        health.below_domains -= u64::from(distinct && count + 1 == self.target);
    }

    pub fn select(
        &self,
        fetch: &mut Fetcher,
        health: &mut GroupHealth,
        item: &Item,
        key: &str,
        owners: &[Endpoint],
        held: bool,
    ) -> bool {
        let desired = self.placement(key);
        if desired.contains(&self.me) {
            health.assigned_chunks += 1;
            return true;
        }
        let missing = |id: &Id| !owners.contains(&self.members[id].peer);
        let full = |id: &Id| self.members[id].constrained && missing(id);
        let deficit = desired.iter().filter(|id| full(id)).count();
        // Where the item belongs once this peer is gone
        let mut homes = desired.clone();
        if deficit > 0 {
            let mut spare = self
                .members
                .iter()
                .filter(|(id, m)| !m.leaving && !desired.contains(id) && (!m.constrained || !missing(id)))
                .map(|(&id, _)| id)
                .collect::<Vec<_>>();
            if !self.leaving {
                spare.push(self.me);
            }
            let mut present: HashSet<_> =
                desired.iter().filter(|id| !missing(id)).map(|id| self.members[id].domain).collect();
            spare.sort_by_cached_key(|id| *blake3::keyed_hash(id, key.as_bytes()).as_bytes());
            let mut repeats = vec![];
            let mut chosen = vec![];
            for id in spare {
                let domain = self.members.get(&id).map_or(self.domain, |m| m.domain);
                if present.insert(domain) {
                    chosen.push(id);
                } else {
                    repeats.push(id);
                }
            }
            let spares: Vec<Id> = chosen.into_iter().chain(repeats).take(deficit).collect();
            if spares.contains(&self.me) {
                health.assigned_chunks += 1;
                return true;
            }
            if self.leaving && !spares.is_empty() {
                homes.retain(|id| !full(id));
                homes.extend(spares);
            }
        }
        if !held {
            return false;
        }
        // Verify all replacements against the repeated layout before release.
        if self.closed
            && self.stable
            && (self.leaving || self.domains.len() >= self.target)
            && !homes.is_empty()
            && homes.iter().all(|id| !missing(id) && self.members[id].plan == self.fingerprint)
        {
            if homes.iter().all(|id| fetch.confirms(self.members[id].peer, item)) {
                health.verified_handoffs += 1;
                return false;
            }
            health.failed_handoffs += 1;
        }
        health.retained_chunks += 1;
        true
    }
}
