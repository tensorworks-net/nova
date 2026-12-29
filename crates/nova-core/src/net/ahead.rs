//! Many small objects at once. Alone, each would cost a round trip, and records compress far better together.
use super::*;

/// Records are smaller, tree nodes larger.
pub(super) const TYPICAL: u64 = 1024;
/// Objects above this size gain little from company.
pub(crate) const SMALL: u64 = 256 * 1024;
/// As many hashes as fit into the body of a request.
const MOST: usize = 16384 / 32;
const TOTAL: usize = MAX_ENCODED;
/// Requests on the way at the same time.
const DEPTH: usize = 4;
const ABSENT: u32 = u32::MAX;
/// How much to ask a peer for at once. It grows while replies come quickly.
const FIRST: u64 = 256 * 1024;
const LAST: u64 = 4 * 1024 * 1024;
/// A cold disk may need longer for all objects than the reader waits. It asks for the rest again.
const GATHERING: Duration = Duration::from_secs(1);
/// Give up on a batch after this many peers in a row that had nothing.
const FRUITLESS: usize = 3;

/// What the caller will read, in this order, and what of it has arrived.
pub(super) struct Ahead {
    queue: Vec<(Hash, u64)>,
    /// Where to continue from an object that has not been asked for.
    places: HashMap<Hash, usize>,
    pub(super) ready: HashMap<Hash, (Vec<u8>, Endpoint)>,
    amount: u64,
}

impl Default for Ahead {
    fn default() -> Self {
        Self { queue: vec![], places: HashMap::new(), ready: HashMap::new(), amount: FIRST }
    }
}

/// Answer with the objects that are here, in the order of their hashes, until the reply is full.
pub(super) fn answer(
    files: &FileStore,
    hashes: &[u8],
    transfer: &mut crate::seeding::Reply<'_>,
    batch: &mut Vec<(Hash, usize)>,
) -> Vec<u8> {
    let mut reply = vec![];
    let begun = Instant::now();
    for hash in hashes.as_chunks().0 {
        if begun.elapsed() > GATHERING {
            break;
        }
        let object = files.whole(hash).ok().flatten();
        if !reply.is_empty() && reply.len() + 4 + object.as_ref().map_or(0, |(_, data)| data.len()) > TOTAL {
            break;
        }
        let object =
            object.filter(|(origin, bytes)| transfer.allow(hash, bytes.len() as u64, *origin)).map(|(_, bytes)| bytes);
        reply.extend(object.as_ref().map_or(ABSENT, |object| object.len() as u32).to_be_bytes());
        if let Some(bytes) = object {
            batch.push((*hash, bytes.len()));
            reply.extend(bytes);
        }
    }
    reply
}

/// What a reply says about each object that was asked for. Those beyond its end did not fit.
fn parse<'a>(mut reply: &'a [u8], hashes: &[Hash]) -> Option<Vec<Option<&'a [u8]>>> {
    let mut objects = vec![];
    for hash in hashes {
        let Some((len, rest)) = reply.split_at_checked(4) else { break };
        reply = rest;
        let len = u32::from_be_bytes(len.try_into().unwrap());
        objects.push(if len == ABSENT {
            None
        } else {
            let (object, rest) = reply.split_at_checked(len as usize)?;
            reply = rest;
            Some(Some(object).filter(|object| crate::files::hash_bytes(object) == *hash)?)
        });
    }
    reply.is_empty().then_some(objects)
}

impl Fetcher {
    /// Name the small objects that will be read next and about how large they are.
    pub(crate) fn read_ahead(&mut self, next: impl IntoIterator<Item = (Hash, u64)>) {
        let ahead = &mut self.ahead;
        ahead.queue = next.into_iter().collect();
        ahead.places = ahead.queue.iter().enumerate().rev().map(|(i, (hash, _))| (*hash, i)).collect();
        // What earlier callers left behind
        if ahead.ready.values().map(|(object, _)| object.len() as u64).sum::<u64>() > LAST {
            ahead.ready.clear();
        }
    }

    /// Whether an object was named and not read yet.
    pub(crate) fn expects(&self, hash: &Hash) -> bool {
        self.ahead.ready.contains_key(hash) || self.ahead.places.contains_key(hash)
    }

    /// An object that was named before, together with those after it.
    pub(crate) fn ahead(&mut self, hash: &Hash) -> Option<Vec<u8>> {
        if let Some(&place) = self.ahead.places.get(hash) {
            if !self.ahead.ready.contains_key(hash) {
                self.gather(place);
            }
        }
        let (object, peer) = self.ahead.ready.remove(hash)?;
        self.last_source = Some(peer);
        Some(object)
    }

    fn gather(&mut self, place: usize) {
        let mut wanted = vec![];
        let mut amount = 0;
        // The caller reads what is stored or preserved here by itself.
        let preserved = crate::replication::object_dirs(self.files.base());
        let here = |hash: &Hash| {
            let names = [hex::encode(hash), format!("r{}", crate::protocol::range_key(hash, 0))];
            self.files.has(hash) || preserved.iter().any(|dir| names.iter().any(|name| dir.join(name).is_file()))
        };
        for (hash, size) in &self.ahead.queue[place..] {
            if wanted.len() == DEPTH * MOST || (amount > 0 && amount + size > self.ahead.amount) {
                break;
            }
            // Each is asked for once. A caller asks for what is missing by itself, at more peers.
            if self.ahead.places.remove(hash).is_some() && !self.ahead.ready.contains_key(hash) && !here(hash) {
                wanted.push((*hash, *size));
                amount += size;
            }
        }
        let mut fruitless = 0;
        for peer in self.peers.clone() {
            if wanted.len() < 2 || fruitless == FRUITLESS || self.cancelled() {
                return;
            }
            *self.asking.lock().unwrap() = Some(peer);
            let before = wanted.len();
            let result = self.gather_from(peer, &mut wanted);
            fruitless = if wanted.len() < before { 0 } else { fruitless + 1 };
            let Some(at) = self.peers.iter().position(|p| *p == peer) else { continue };
            if result.is_err() {
                self.connections.remove(&peer);
                self.peers[at..].rotate_left(1);
            } else if wanted.len() * 2 <= before {
                // It had most of them, so it probably has the next ones.
                self.peers[..=at].rotate_right(1);
            }
        }
    }

    /// Take what a peer has of these.
    fn gather_from(&mut self, peer: Endpoint, wanted: &mut Vec<(Hash, u64)>) -> io::Result<()> {
        let mut absent = HashSet::new();
        while !self.cancelled() {
            let mut batches = vec![vec![]];
            let mut amount = 0;
            for (hash, size) in wanted.iter().filter(|(hash, _)| !absent.contains(hash)) {
                if batches.last().unwrap().len() == MOST || (amount > 0 && amount + size + 4 > TOTAL as u64) {
                    if batches.len() == DEPTH {
                        break;
                    }
                    batches.push(vec![]);
                    amount = 0;
                }
                batches.last_mut().unwrap().push(*hash);
                amount += size + 4;
            }
            if batches[0].is_empty() {
                break;
            }
            let request = |hashes: &Vec<Hash>| {
                let length = (hashes.len() as u64 * 32).to_be_bytes();
                [[0; 32].as_slice(), &BATCH.to_be_bytes(), &length, &hashes.concat()].concat()
            };
            let requests = batches.iter().map(request).collect();
            let (limits, cancel) = (self.limits.clone(), self.cancel.clone());
            let turn = limits.down().turn(|| cancel.as_ref().is_some_and(crate::DownloadCancel::is_cancelled));
            let begun = Instant::now();
            let replies = self.exchange_all(peer, requests, TOTAL)?;
            drop(turn);
            let amount = &mut self.ahead.amount;
            if begun.elapsed() < Duration::from_secs(1) {
                *amount = (*amount * 2).min(LAST);
            } else if begun.elapsed() > Duration::from_secs(4) {
                *amount = (*amount / 2).max(FIRST / 2);
            }
            let mut settled = false;
            for (hashes, reply) in batches.iter().zip(&replies) {
                crate::replication::RECEIVED.fetch_add(reply.len() as u64, std::sync::atomic::Ordering::Relaxed);
                let objects = parse(reply, hashes).ok_or(io::ErrorKind::InvalidData)?;
                for (hash, object) in hashes.iter().zip(objects) {
                    settled = true;
                    match object {
                        Some(object) => {
                            if let Some(line) = self.connections.get(&peer) {
                                limits.traffic.item(self.files.alias(hash), line.id, Way::Down).add(object.len());
                            }
                            self.ahead.ready.insert(*hash, (object.to_vec(), peer));
                        }
                        None => drop(absent.insert(*hash)),
                    }
                }
            }
            wanted.retain(|(hash, _)| !self.ahead.ready.contains_key(hash));
            if !settled {
                break;
            }
        }
        Ok(())
    }
}
