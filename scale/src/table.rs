//! One node's peer table on a LAN, as an event simulation of `nova-core`'s discovery loop.
//!
//! Peers announce at their own phase of the two-second tick. A new entry is pinged at once. Each tick pings the
//! entries that `nova-core` finds due: verified peers rarely while they announce, the others every time. The first
//! PONG queues an identity check, which a few workers run, and later ones are sealed and renew the proof. Failed
//! checks back off. When the table is full, an announcement displaces the oldest entry without a valid proof, unless
//! its check is running.
use crate::{rng::Rng, CAP};
use nova_core::model::{
    ping_due, present, probe_retry, ANNOUNCE_INTERVAL, CONNECT_TIMEOUT, PROBE_QUEUE, PROBE_WORKERS, PROOF_LIFETIME,
    RECHECK, RESEAL,
};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    time::Duration,
};

const NONE: u32 = u32::MAX;
/// Simulated time in microseconds.
type Time = u64;
const fn micros(d: Duration) -> Time {
    d.as_micros() as Time
}
const TICK: Time = micros(ANNOUNCE_INTERVAL);
const RTT: Time = 500;
/// Spacing of replies to one sweep of the table.
const SPACING: Time = 10;
pub const SECONDS: u64 = 240;
const STEADY: u64 = 120;

#[derive(Clone, Copy, Debug)]
pub struct Lan {
    pub peers: usize,
    /// Duration of a successful identity check.
    pub probe_ms: f64,
    /// Chance of losing each datagram.
    pub loss: f64,
    /// Share of peers replaced by new ones each tick.
    pub churn: f64,
    /// Share of hosts that announce but refuse TCP connections.
    pub unreachable: f64,
}
impl Default for Lan {
    fn default() -> Self {
        Self { peers: 10_000, probe_ms: 5., loss: 0., churn: 0., unreachable: 0. }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Table {
    pub peers: usize,
    pub probe_ms: f64,
    pub loss: f64,
    pub churn_per_tick: f64,
    pub unreachable: f64,
    pub live: BTreeMap<u64, usize>,
    pub steady_min: usize,
    pub steady_mean: f64,
    pub unique_verified: usize,
    pub probe_queue_refusals: u64,
    pub displaced: u64,
    /// Pings a second in the second half of the run.
    pub steady_pings: f64,
    /// Identity checks by TCP a second in the same time.
    pub steady_checks: f64,
    /// Longest time a peer that went away stayed listed as verified.
    pub longest_stale_seconds: f64,
    /// Entries at each second: no proof, being checked, verified.
    #[serde(skip)]
    pub history: Vec<[usize; 3]>,
    /// Each place in the table at each second: ' ' empty, '0' no proof, '1' being checked, '2' verified.
    #[serde(skip)]
    pub places: Vec<String>,
}

struct Entry {
    peer: u32,
    generation: u32,
    since: Time,
    at: Time,
    heard: Time,
    waiting: bool,
    left: Option<Time>,
    verified: Option<Time>,
    probing: bool,
    failures: u32,
    retry: Time,
    online: bool,
    counted: bool,
    occupied: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    Pong,
    Checked { ok: bool },
    Expired { proof: Time },
}

/// Time, order of insertion, slot, generation and kind.
type Scheduled = (Time, u64, u32, u32, Event);

struct Sim<'a> {
    lan: Lan,
    rng: &'a mut Rng,
    table: Vec<Entry>,
    free: Vec<u32>,
    slot: Vec<u32>,
    refuses: Vec<bool>,
    unproven: BTreeSet<(Time, u32)>,
    events: BinaryHeap<Reverse<Scheduled>>,
    order: u64,
    workers: [Time; PROBE_WORKERS],
    outstanding: usize,
    unique: usize,
    refused: u64,
    displaced: u64,
    pings: u64,
    checks: u64,
    stale: Time,
}

impl Entry {
    fn proven(&self, now: Time) -> bool {
        self.verified.is_some_and(|at| now - at < micros(PROOF_LIFETIME))
    }
    fn present(&self, now: Time) -> bool {
        present(since(self.at, now), Some(since(self.heard, now)), self.proven(now))
    }
    fn ping_due(&self, now: Time) -> bool {
        let proof = self.verified.map(|at| since(at, now));
        ping_due(since(self.at, now), Some(since(self.heard, now)), proof, self.waiting)
    }
}

fn since(at: Time, now: Time) -> Duration {
    Duration::from_micros(now.saturating_sub(at))
}

impl Sim<'_> {
    fn schedule(&mut self, at: Time, slot: u32, event: Event) {
        self.order += 1;
        self.events.push(Reverse((at, self.order, slot, self.table[slot as usize].generation, event)));
    }

    fn ping(&mut self, slot: u32, now: Time) {
        self.table[slot as usize].waiting = true;
        self.pings += u64::from(now >= STEADY * 1_000_000);
        let arrives = |rng: &mut Rng, loss| !rng.chance(loss);
        if self.table[slot as usize].online && arrives(self.rng, self.lan.loss) && arrives(self.rng, self.lan.loss) {
            self.schedule(now + RTT, slot, Event::Pong);
        }
    }

    fn remove(&mut self, slot: u32) {
        let e = &mut self.table[slot as usize];
        self.unproven.remove(&(e.since, slot));
        e.occupied = false;
        e.generation += 1;
        if e.online {
            self.slot[e.peer as usize] = NONE;
        }
        self.free.push(slot);
    }

    fn hello(&mut self, peer: usize, now: Time) {
        if self.rng.chance(self.lan.loss) {
            return;
        }
        if self.slot[peer] != NONE {
            self.table[self.slot[peer] as usize].heard = now;
            return;
        }
        let stale = self.unproven.iter().take_while(|(since, _)| now - since > TICK).map(|(_, slot)| *slot);
        let stale = stale.into_iter().find(|slot| !self.table[*slot as usize].probing);
        if self.free.is_empty() && stale.is_none() {
            return;
        }
        if self.free.is_empty() {
            self.remove(stale.unwrap());
            self.displaced += 1;
        }
        let slot = self.free.pop().unwrap();
        let e = &mut self.table[slot as usize];
        *e = Entry {
            peer: peer as u32,
            generation: e.generation,
            since: now,
            at: now,
            heard: now,
            waiting: false,
            left: None,
            verified: None,
            probing: false,
            failures: 0,
            retry: now,
            online: true,
            counted: false,
            occupied: true,
        };
        self.slot[peer] = slot;
        self.unproven.insert((now, slot));
        self.ping(slot, now);
    }

    fn pong(&mut self, slot: u32, now: Time) {
        let e = &mut self.table[slot as usize];
        e.at = now;
        e.waiting = false;
        if e.proven(now) && now - e.verified.unwrap() >= micros(RESEAL) {
            return self.prove(slot, now);
        }
        if e.probing || now < e.retry || e.verified.is_some_and(|at| now - at <= micros(RECHECK)) {
            return;
        }
        if self.outstanding >= PROBE_WORKERS + PROBE_QUEUE {
            self.refused += 1;
            return;
        }
        e.probing = true;
        self.outstanding += 1;
        let ok = e.online && !self.refuses[e.peer as usize];
        let takes = if ok { (self.lan.probe_ms * 1000.) as Time } else { micros(CONNECT_TIMEOUT) };
        let worker = self.workers.iter_mut().min().unwrap();
        *worker = now.max(*worker) + takes;
        let done = *worker;
        self.schedule(done, slot, Event::Checked { ok });
    }

    fn checked(&mut self, slot: u32, now: Time, ok: bool) {
        let e = &mut self.table[slot as usize];
        e.probing = false;
        if !ok {
            e.failures += 1;
            e.retry = now + micros(probe_retry(e.failures));
            return;
        }
        e.failures = 0;
        self.unique += usize::from(!e.counted);
        e.counted = true;
        self.checks += u64::from(now >= STEADY * 1_000_000);
        self.unproven.remove(&(e.since, slot));
        self.prove(slot, now);
    }

    fn prove(&mut self, slot: u32, now: Time) {
        self.table[slot as usize].verified = Some(now);
        self.schedule(now + micros(PROOF_LIFETIME), slot, Event::Expired { proof: now });
    }

    fn drain(&mut self, until: Time) {
        while let Some(Reverse((at, _, slot, generation, event))) = self.events.peek().copied() {
            if at > until {
                break;
            }
            self.events.pop();
            let checked = matches!(event, Event::Checked { .. });
            self.outstanding -= usize::from(checked);
            if self.table[slot as usize].generation != generation {
                continue;
            }
            match event {
                Event::Pong => self.pong(slot, at),
                Event::Checked { ok } => self.checked(slot, at, ok),
                Event::Expired { proof } => {
                    let e = &self.table[slot as usize];
                    if e.verified == Some(proof) {
                        self.unproven.insert((e.since, slot));
                    }
                }
            }
        }
    }

    fn tick(&mut self, now: Time) {
        for slot in 0..self.table.len() as u32 {
            let e = &self.table[slot as usize];
            if e.occupied && !e.present(now) {
                if let Some(left) = e.left.filter(|_| e.verified.is_some()) {
                    self.stale = self.stale.max(now - left);
                }
                self.remove(slot);
            }
        }
        let mut order: Vec<_> = (0..self.table.len() as u32)
            .filter(|s| self.table[*s as usize].occupied && self.table[*s as usize].ping_due(now))
            .collect();
        self.rng.shuffle(&mut order);
        for (i, slot) in order.into_iter().enumerate() {
            self.ping(slot, now + i as Time * SPACING);
        }
    }

    fn replace_peers(&mut self, now: Time) {
        let n = (self.lan.peers as f64 * self.lan.churn).round() as usize;
        if n == 0 {
            return;
        }
        for peer in self.rng.sample(self.lan.peers, n) {
            if self.slot[peer] != NONE {
                let e = &mut self.table[self.slot[peer] as usize];
                e.online = false;
                e.left = Some(now);
                self.slot[peer] = NONE;
            }
            self.refuses[peer] = self.rng.chance(self.lan.unreachable);
        }
    }

    fn places(&self, now: Time) -> String {
        let place = |e: &Entry| match e {
            e if !e.occupied || !e.present(now) => ' ',
            e if e.proven(now) => '2',
            e if e.probing => '1',
            _ => '0',
        };
        self.table.iter().map(place).collect()
    }
}

fn census(places: &str) -> [usize; 3] {
    ['0', '1', '2'].map(|state| places.chars().filter(|c| *c == state).count())
}

pub fn simulate(rng: &mut Rng, lan: Lan) -> Table {
    let share = |p: f64| (0. ..=1.).contains(&p);
    assert!(lan.peers > 0 && lan.probe_ms > 0. && share(lan.loss) && share(lan.churn) && share(lan.unreachable));
    let mut hellos: Vec<(Time, u32)> = (0..lan.peers as u32).map(|i| (rng.below(TICK as usize) as Time, i)).collect();
    hellos.sort_unstable();
    let refuses = (0..lan.peers).map(|_| rng.chance(lan.unreachable)).collect();
    let empty = || Entry {
        peer: 0,
        generation: 0,
        since: 0,
        at: 0,
        heard: 0,
        waiting: false,
        left: None,
        verified: None,
        probing: false,
        failures: 0,
        retry: 0,
        online: false,
        counted: false,
        occupied: false,
    };
    let mut sim = Sim {
        lan,
        rng,
        table: (0..CAP).map(|_| empty()).collect(),
        free: (0..CAP as u32).rev().collect(),
        slot: vec![NONE; lan.peers],
        refuses,
        unproven: BTreeSet::new(),
        events: BinaryHeap::new(),
        order: 0,
        workers: [0; PROBE_WORKERS],
        outstanding: 0,
        unique: 0,
        refused: 0,
        displaced: 0,
        pings: 0,
        checks: 0,
        stale: 0,
    };
    let mut places = vec![" ".repeat(CAP)];
    for round in 0..SECONDS / 2 {
        let start = round * TICK;
        if round > 0 {
            sim.replace_peers(start);
        }
        sim.tick(start);
        let mut half = false;
        for &(phase, peer) in &hellos {
            if !half && phase >= TICK / 2 {
                half = true;
                sim.drain(start + TICK / 2);
                places.push(sim.places(start + TICK / 2));
            }
            sim.drain(start + phase);
            sim.hello(peer as usize, start + phase);
        }
        if !half {
            sim.drain(start + TICK / 2);
            places.push(sim.places(start + TICK / 2));
        }
        sim.drain(start + TICK);
        places.push(sim.places(start + TICK));
    }
    let history: Vec<_> = places.iter().map(|p| census(p)).collect();
    let steady: Vec<_> = history[STEADY as usize..].iter().map(|c| c[2]).collect();
    Table {
        peers: lan.peers,
        probe_ms: lan.probe_ms,
        loss: lan.loss,
        churn_per_tick: lan.churn,
        unreachable: lan.unreachable,
        live: [2, 10, 30, 60, 120, 240].map(|s| (s, history[s as usize][2])).into(),
        steady_min: *steady.iter().min().unwrap(),
        steady_mean: steady.iter().sum::<usize>() as f64 / steady.len() as f64,
        unique_verified: sim.unique,
        probe_queue_refusals: sim.refused,
        displaced: sim.displaced,
        steady_pings: sim.pings as f64 / (SECONDS - STEADY) as f64,
        steady_checks: sim.checks as f64 / (SECONDS - STEADY) as f64,
        longest_stale_seconds: sim.stale as f64 / 1e6,
        history,
        places,
    }
}
