//! How a new version reaches followers on one LAN after the publisher announces it.
//!
//! A follower acts on an announcement only if the sender is in its verified peer table. It then connects to that
//! sender, which serves a bounded number of clients and drops the rest. A follower that was dropped waits before
//! asking the same sender again, and meanwhile can ask anyone else who has the version. Followers who missed every
//! announcement send their old head once per quiet cycle, and up-to-date peers answer.
//! One attempt per follower runs at a time. Content is not transferred.
use crate::{rng::Rng, CAP};
use nova_core::model::{ANNOUNCE_INTERVAL, BATCH, MAX_CLIENTS, RETRY};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
};

const TICK: f64 = ANNOUNCE_INTERVAL.as_secs() as f64;
/// Announcements of a changed head before the slower rotation resumes.
const BURST: u32 = 3;
const LIMIT: f64 = 1800.;

#[derive(Clone, Copy, Debug)]
pub struct Spread {
    pub followers: usize,
    /// Peers on the LAN, including those that do not follow this index. They compete for places in each table.
    pub lan: usize,
    /// Followed indexes per peer. They share each announcement batch.
    pub topics: usize,
    /// Time a client occupies one of the sender's connections.
    pub pull_ms: f64,
    /// Chance of losing each datagram. Announcements are sent twice.
    pub loss: f64,
    /// Seconds until the publisher disconnects.
    pub publisher_leaves: Option<f64>,
}
impl Default for Spread {
    fn default() -> Self {
        Self { followers: 1000, lan: 1001, topics: 1, pull_ms: 50., loss: 0., publisher_leaves: None }
    }
}

/// One follower receiving the version. Peer 0 is the publisher.
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
pub struct Update {
    pub peer: usize,
    pub from: usize,
    pub start: f64,
    pub done: f64,
    pub hop: u32,
}

#[derive(Serialize, Clone, Debug)]
pub struct Outcome {
    pub followers: usize,
    pub lan: usize,
    pub topics: usize,
    pub pull_ms: f64,
    pub loss: f64,
    pub publisher_leaves: Option<f64>,
    pub updated: usize,
    pub seconds_to_50: Option<f64>,
    pub seconds_to_90: Option<f64>,
    pub seconds_to_99: Option<f64>,
    pub seconds_to_all: Option<f64>,
    pub from_publisher: usize,
    pub forwarders: usize,
    pub max_hops: u32,
    pub dropped_connections: u64,
    #[serde(skip)]
    pub updates: Vec<Update>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Event {
    Leave,
    /// `updated` separates turns scheduled for the old head from those for the new one.
    Announce {
        peer: usize,
        updated: bool,
    },
    Pulled {
        peer: usize,
        from: usize,
        start: f64,
    },
}
#[derive(PartialEq)]
struct At(f64, u64);
impl Eq for At {}
impl PartialOrd for At {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for At {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0).then(self.1.cmp(&other.1))
    }
}

struct Sim<'a> {
    spread: Spread,
    rng: &'a mut Rng,
    salt: u64,
    phase: Vec<f64>,
    hop: Vec<Option<u32>>,
    busy: Vec<bool>,
    clients: Vec<usize>,
    said: Vec<u32>,
    failed: HashMap<(usize, usize), f64>,
    gone: bool,
    queue: BinaryHeap<Reverse<(At, usize)>>,
    events: Vec<Event>,
    dropped: u64,
    updates: Vec<Update>,
}

impl Sim<'_> {
    fn schedule(&mut self, at: f64, event: Event) {
        self.events.push(event);
        self.queue.push(Reverse((At(at, self.events.len() as u64), self.events.len() - 1)));
    }

    /// Whether `peer` holds `other` in its table. Large LANs give each table an independent random subset.
    fn knows(&self, peer: usize, other: usize) -> bool {
        let others = self.spread.lan - 1;
        if others <= CAP {
            return true;
        }
        let mut x = self.salt ^ ((peer as u64) << 32 | other as u64);
        for shift in [30, 27] {
            x = (x ^ (x >> shift)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        }
        ((x ^ (x >> 31)) >> 11) as f64 / (1u64 << 53) as f64 * (others as f64) < CAP as f64
    }

    fn ask(&mut self, peer: usize, from: usize, now: f64) {
        if self.busy[peer]
            || self.hop[peer].is_some()
            || !self.knows(peer, from)
            || self.failed.get(&(peer, from)).is_some_and(|until| now < *until)
        {
            return;
        }
        if self.clients[from] >= MAX_CLIENTS {
            self.dropped += 1;
            self.failed.insert((peer, from), now + RETRY.as_secs_f64());
            return;
        }
        self.clients[from] += 1;
        self.busy[peer] = true;
        let takes = self.spread.pull_ms / 1000. * (0.5 + self.rng.unit());
        self.schedule(now + takes, Event::Pulled { peer, from, start: now });
    }

    fn cycle(&self) -> f64 {
        (TICK * self.spread.topics.div_ceil(BATCH) as f64).max(60. * TICK)
    }

    fn announce(&mut self, peer: usize, now: f64) {
        if peer == 0 && self.gone {
            return;
        }
        let heard = 1. - self.spread.loss * self.spread.loss;
        let n = self.spread.followers + 1;
        let first = self.rng.below(n);
        let others = (0..n).map(move |i| (first + i) % n).filter(move |i| *i != peer);
        if self.hop[peer].is_some() {
            self.said[peer] += 1;
            // The first announcement has priority. Later ones in the burst share the batch with other topics.
            let shown = self.said[peer] == 1
                || self.said[peer] > BURST
                || self.rng.unit() * self.spread.topics as f64 <= BATCH as f64;
            if shown {
                for other in others {
                    if self.hop[other].is_none() && self.rng.unit() < heard {
                        self.ask(other, peer, now);
                    }
                }
            }
            let next = if self.said[peer] < BURST { TICK } else { self.cycle() };
            self.schedule(now + next, Event::Announce { peer, updated: true });
        } else {
            for other in others {
                if self.hop[other].is_some()
                    && !(other == 0 && self.gone)
                    && self.knows(other, peer)
                    && self.rng.unit() < heard * (1. - self.spread.loss)
                {
                    self.ask(peer, other, now);
                    if self.busy[peer] {
                        break;
                    }
                }
            }
            let next = now + self.cycle();
            self.schedule(next, Event::Announce { peer, updated: false });
        }
    }

    fn pulled(&mut self, peer: usize, from: usize, start: f64, now: f64) {
        self.busy[peer] = false;
        self.clients[from] -= 1;
        if from == 0 && self.gone {
            self.failed.insert((peer, from), now + RETRY.as_secs_f64());
            return;
        }
        let hop = self.hop[from].unwrap() + 1;
        self.hop[peer] = Some(hop);
        self.updates.push(Update { peer, from, start, done: now, hop });
        let next = self.phase[peer] + ((now - self.phase[peer]) / TICK).ceil() * TICK;
        self.schedule(next, Event::Announce { peer, updated: true });
    }
}

pub fn simulate(rng: &mut Rng, spread: Spread) -> Outcome {
    assert!(
        spread.followers > 0
            && spread.lan > spread.followers
            && spread.topics > 0
            && spread.pull_ms > 0.
            && (0. ..1.).contains(&spread.loss)
    );
    let n = spread.followers + 1;
    let salt = rng.next_u64();
    let phase: Vec<_> = (0..n).map(|_| rng.unit() * TICK).collect();
    let mut sim = Sim {
        spread,
        rng,
        salt,
        phase,
        hop: vec![None; n],
        busy: vec![false; n],
        clients: vec![0; n],
        said: vec![0; n],
        failed: HashMap::new(),
        gone: false,
        queue: BinaryHeap::new(),
        events: vec![],
        dropped: 0,
        updates: vec![],
    };
    sim.hop[0] = Some(0);
    sim.schedule(0., Event::Announce { peer: 0, updated: true });
    if let Some(at) = spread.publisher_leaves {
        sim.schedule(at, Event::Leave);
    }
    // Followers are somewhere in their quiet cycle when the version appears.
    let cycle = sim.cycle();
    for peer in 1..n {
        let at = sim.rng.unit() * cycle;
        sim.schedule(at, Event::Announce { peer, updated: false });
    }
    while let Some(Reverse((At(now, _), event))) = sim.queue.pop() {
        if now > LIMIT || sim.updates.len() == spread.followers {
            break;
        }
        match sim.events[event] {
            Event::Leave => sim.gone = true,
            Event::Announce { peer, updated } if updated == sim.hop[peer].is_some() => sim.announce(peer, now),
            Event::Announce { .. } => {}
            Event::Pulled { peer, from, start } => sim.pulled(peer, from, start, now),
        }
    }
    let updates = sim.updates;
    let reached = |share: f64| {
        let wanted = (spread.followers as f64 * share).ceil() as usize;
        updates.get(wanted - 1).map(|u| u.done)
    };
    let sources: HashSet<_> = updates.iter().map(|u| u.from).filter(|p| *p != 0).collect();
    Outcome {
        followers: spread.followers,
        lan: spread.lan,
        topics: spread.topics,
        pull_ms: spread.pull_ms,
        loss: spread.loss,
        publisher_leaves: spread.publisher_leaves,
        updated: updates.len(),
        seconds_to_50: reached(0.5),
        seconds_to_90: reached(0.9),
        seconds_to_99: reached(0.99),
        seconds_to_all: reached(1.),
        from_publisher: updates.iter().filter(|u| u.from == 0).count(),
        forwarders: sources.len(),
        max_hops: updates.iter().map(|u| u.hop).max().unwrap_or(0),
        dropped_connections: sim.dropped,
        updates,
    }
}
