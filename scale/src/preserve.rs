//! A preservation group on a private network over years: hosts and sites fail, reboot and are replaced, and every
//! member repairs at a finite speed. Used to compare changes to the protocol's repair.
//!
//! Losing data takes several failures within one repair, which is too rare to wait for. Each run therefore follows
//! an ordinary history, and from every failure it forks futures in which further failures are frequent, weighted
//! back to their true odds. Within a fork, loss is the chance per second that the next failure takes a last copy.
use crate::rng::Rng;
use nova_core::model::{place, PEER_TIMEOUT};
use serde::Serialize;
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    rc::Rc,
    sync::Arc,
};

const HOUR: f64 = 3600.;
const DAY: f64 = 24. * HOUR;
const YEAR: f64 = 365.25 * DAY;
/// Groups are probed on every fourth maintenance tick of 15 seconds, and unchanged ones checked after 300.
const PROBE: f64 = 60.;
const RECHECK: f64 = 300.;
const SLOTS: usize = 24;
const NOBODY: u16 = u16::MAX;

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// The shipped rule, over the members that answer now.
    Online,
    /// The same walk over the whole roster, passing over absent members.
    Roster,
    /// Rank all present members for each part by a hash of both, and take the best from each new site. Only a lost
    /// member's pieces move, and they scatter over everyone.
    Scattered,
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct Rules {
    pub placement: Placement,
    /// Repair at once, fewest copies first, and verify held data afterward. Otherwise the running pass
    /// finishes, then a new one visits held and missing parts in a random order.
    pub urgent: bool,
    /// Absence before a member counts as gone.
    pub grace_minutes: f64,
}
/// Until December 2026: verification first, then repair.
pub const BEFORE: Rules = Rules { placement: Placement::Online, urgent: false, grace_minutes: 0. };
/// What `nova-core` does: repair at once, fewest copies first.
pub const SHIPPED: Rules = Rules { urgent: true, ..BEFORE };
pub const SCATTERED: Rules = Rules { placement: Placement::Scattered, ..SHIPPED };

#[derive(Serialize, Clone, Copy, Debug)]
pub struct Network {
    pub sites: usize,
    pub hosts_per_site: usize,
    pub parts: usize,
    pub terabytes: f64,
    /// Pieces stored of each part, and how many of them restore it. One is plain copies.
    pub pieces: usize,
    pub needed: usize,
    /// Megabytes per second for one host.
    pub network: f64,
    pub disk: f64,
    pub host_years: f64,
    /// Share of departures that members announce, so that others copy their data first.
    pub announced: f64,
    pub site_years: f64,
    pub reboots_per_year: f64,
    pub reboot_minutes: f64,
    pub site_outages_per_year: f64,
    pub site_outage_hours: f64,
    pub replace_days: f64,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            sites: 6,
            hosts_per_site: 4,
            parts: 4096,
            terabytes: 10.,
            pieces: 3,
            needed: 1,
            network: 100.,
            disk: 200.,
            host_years: 3.,
            announced: 0.,
            site_years: 100.,
            reboots_per_year: 12.,
            reboot_minutes: 30.,
            site_outages_per_year: 1.,
            site_outage_hours: 2.,
            replace_days: 1.,
        }
    }
}

#[derive(Serialize, Clone, Copy, Debug)]
pub struct Survival {
    #[serde(flatten)]
    pub rules: Rules,
    #[serde(flatten)]
    pub network: Network,
    /// Stored bytes for each byte of data, by design and on average.
    pub storage: f64,
    pub storage_seen: f64,
    /// Expected losses of at least one part in a year, with its standard error.
    pub loss_per_year: f64,
    pub error: f64,
    /// Expected gigabytes lost in a year.
    pub lost_gb: f64,
    /// Hours from a failure until every part is whole again.
    pub repair_hours: f64,
    /// Terabytes destroyed, copied, and read again before releasing spare copies, in a year.
    pub destroyed_tb: f64,
    pub copied_tb: f64,
    pub confirmed_tb: f64,
    /// Losses that happened in the ordinary histories.
    pub seen: u64,
    pub years: f64,
}

#[derive(Clone, Copy)]
struct Holders {
    host: [u16; SLOTS],
    piece: [u8; SLOTS],
    len: u8,
}
impl Holders {
    fn hosts(&self) -> &[u16] {
        &self.host[..self.len as usize]
    }
    fn has(&self, h: usize) -> bool {
        self.hosts().contains(&(h as u16))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Start,
    Copied(u32),
    Released(u32),
    Finish,
    /// The view may drop this host if it has been away since the given outage.
    Absent,
    LeaveDue,
    RebootDue,
    Back,
    Replaced,
    SiteOutageDue,
    SiteBack,
}
#[derive(Clone, Copy)]
struct Event {
    at: f64,
    order: u64,
    who: u16,
    turn: u32,
    kind: Kind,
}
impl PartialEq for Event {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Event {}
impl PartialOrd for Event {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Event {
    fn cmp(&self, o: &Self) -> Ordering {
        o.at.total_cmp(&self.at).then(o.order.cmp(&self.order))
    }
}

#[derive(Clone, Default)]
struct Host {
    id: u64,
    dead: bool,
    leaving: bool,
    /// Outages in progress: its own and its site's.
    away: u8,
    outage: u32,
    present: bool,
    /// Cancels scheduled work when it changes.
    turn: u32,
    busy: bool,
    waiting: bool,
    held: u32,
    plan: u64,
    /// The last plan a whole pass finished with.
    settled: u64,
    work: Arc<Vec<(u32, bool)>>,
    next: usize,
    retry: bool,
}
impl Host {
    fn up(&self) -> bool {
        !self.dead && self.away == 0
    }
}

type Desired = Arc<Vec<[u16; 8]>>;
/// A set of parts for each host.
type Parts = Vec<Vec<u64>>;
/// Layouts by present members and all identities, since the same few recur at every reboot.
type Layouts = Rc<RefCell<HashMap<(u64, u64), (Desired, Arc<Parts>)>>>;

fn parts(words: impl Iterator<Item = u64>) -> impl Iterator<Item = usize> {
    words.enumerate().flat_map(|(i, mut w)| {
        std::iter::from_fn(move || {
            let bit = (w != 0).then(|| w.trailing_zeros() as usize)?;
            w &= w - 1;
            Some(i * 64 + bit)
        })
    })
}

struct Group {
    n: Network,
    rules: Rules,
    rng: Rng,
    now: f64,
    order: u64,
    queue: BinaryHeap<Event>,
    hosts: Vec<Host>,
    slots: Arc<Vec<u64>>,
    holders: Vec<Holders>,
    /// Hosts and sites whose loss alone would lose the part.
    fatal: Vec<(u64, u64)>,
    fatal_hosts: Vec<u32>,
    fatal_sites: Vec<u32>,
    short: usize,
    lost: bool,
    epoch: u64,
    desired: Desired,
    wanted: Arc<Parts>,
    layouts: Layouts,
    held: Parts,
    stored: u64,
    destroyed: u64,
    copied: u64,
    confirmed: u64,
    log: Option<Vec<Change>>,
}

/// A copy that appeared or went, for drawing.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct Change {
    pub hours: f64,
    pub part: usize,
    pub host: usize,
    pub stored: bool,
}

fn mix(a: u64, b: u64) -> u64 {
    let mut x = a ^ b.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The shipped walk over a fixed roster: sites in turn from the part's own start, one member each, passing over
/// absent members and empty sites. Only the pieces of absent members get a new place.
pub fn place_on_roster(sites: &[Vec<Option<u16>>], pieces: usize, slot: u64) -> Vec<u16> {
    let d = sites.len();
    let width = pieces.min(d);
    let start = ((slot >> 32) % d as u64) as usize * if d > width { width } else { 1 } % d;
    let column = (slot & 0xffff_ffff) as usize;
    let mut chosen: Vec<u16> = Vec::with_capacity(pieces);
    let rows = sites.iter().map(Vec::len).max().unwrap_or(0);
    for _ in 0..rows {
        for offset in 0..d {
            let site = &sites[(start + offset) % d];
            let next = (0..site.len())
                .filter_map(|i| site[(column % site.len() + i) % site.len()])
                .find(|h| !chosen.contains(h));
            chosen.extend(next);
            if chosen.len() == pieces {
                return chosen;
            }
        }
    }
    chosen
}

/// The best-ranked member of each site in rank order, then second members once the sites run out.
pub fn place_scattered(sites: &[Vec<(u64, u16)>], pieces: usize, slot: u64) -> Vec<u16> {
    let mut left: Vec<(u64, usize, u16)> = sites
        .iter()
        .enumerate()
        .flat_map(|(s, hosts)| hosts.iter().map(move |(id, h)| (mix(slot, *id), s, *h)))
        .collect();
    let mut used = vec![0; sites.len()];
    let mut chosen = Vec::with_capacity(pieces);
    while chosen.len() < pieces {
        let Some(i) = (0..left.len()).min_by_key(|i| (used[left[*i].1], left[*i].0)) else { break };
        let (_, s, h) = left.swap_remove(i);
        used[s] += 1;
        chosen.push(h);
    }
    chosen
}

impl Group {
    fn new(n: Network, rules: Rules, seed: u64) -> Self {
        let count = n.sites * n.hosts_per_site;
        assert!(count <= 64 && n.pieces <= 8 && n.pieces <= count && n.needed >= 1 && n.needed < n.pieces);
        let mut rng = Rng::new(seed);
        let hosts = (0..count).map(|_| Host { id: rng.next_u64(), present: true, ..Default::default() }).collect();
        let slots = Arc::new((0..n.parts).map(|_| rng.next_u64()).collect::<Vec<_>>());
        let empty = Holders { host: [NOBODY; SLOTS], piece: [0; SLOTS], len: 0 };
        let mut g = Self {
            n,
            rules,
            rng,
            now: 0.,
            order: 0,
            queue: BinaryHeap::new(),
            hosts,
            slots,
            holders: vec![empty; n.parts],
            fatal: vec![(0, 0); n.parts],
            fatal_hosts: vec![0; count],
            fatal_sites: vec![0; n.sites],
            short: n.parts,
            lost: false,
            epoch: 0,
            desired: Default::default(),
            wanted: Default::default(),
            layouts: Default::default(),
            held: vec![vec![0; n.parts.div_ceil(64)]; count],
            stored: 0,
            destroyed: 0,
            copied: 0,
            confirmed: 0,
            log: None,
        };
        g.plan();
        for part in 0..n.parts {
            for h in g.desired[part] {
                if h != NOBODY {
                    g.add(part, h as usize);
                }
            }
        }
        (g.copied, g.lost) = (0, false);
        let epoch = g.epoch;
        g.hosts.iter_mut().for_each(|h| (h.plan, h.settled) = (epoch, epoch));
        for h in 0..count {
            g.due(h, Kind::RebootDue, n.reboots_per_year);
            g.due(h, Kind::LeaveDue, n.announced / n.host_years);
        }
        for s in 0..n.sites {
            g.due(s, Kind::SiteOutageDue, n.site_outages_per_year);
        }
        g
    }

    /// The same moment with its own future.
    fn fork(&self, seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
            queue: self.queue.clone(),
            hosts: self.hosts.clone(),
            slots: self.slots.clone(),
            holders: self.holders.clone(),
            fatal: self.fatal.clone(),
            fatal_hosts: self.fatal_hosts.clone(),
            fatal_sites: self.fatal_sites.clone(),
            desired: self.desired.clone(),
            wanted: self.wanted.clone(),
            layouts: self.layouts.clone(),
            held: self.held.clone(),
            log: None,
            ..*self
        }
    }

    fn exp(&mut self, mean: f64) -> f64 {
        -(-self.rng.unit()).ln_1p() * mean
    }
    fn schedule(&mut self, after: f64, who: usize, kind: Kind) {
        self.order += 1;
        let turn = match kind {
            Kind::Start | Kind::Copied(_) | Kind::Released(_) | Kind::Finish => self.hosts[who].turn,
            Kind::Absent => self.hosts[who].outage,
            _ => 0,
        };
        self.queue.push(Event { at: self.now + after, order: self.order, who: who as u16, turn, kind });
    }
    fn due(&mut self, who: usize, kind: Kind, per_year: f64) {
        if per_year > 0. {
            let after = self.exp(YEAR / per_year);
            self.schedule(after, who, kind);
        }
    }

    fn site(&self, host: usize) -> usize {
        host / self.n.hosts_per_site
    }
    fn part_bytes(&self) -> f64 {
        self.n.terabytes * 1e12 / self.n.parts as f64
    }
    fn piece_bytes(&self) -> f64 {
        self.part_bytes() / self.n.needed as f64
    }
    /// Losses of one host in a year, without announced departures.
    fn host_rate(&self) -> f64 {
        (1. - self.n.announced) / self.n.host_years
    }
    fn total_rate(&self) -> f64 {
        (self.hosts.len() as f64 * self.host_rate() + self.n.sites as f64 / self.n.site_years) / YEAR
    }
    fn fatal_rate(&self) -> f64 {
        let count = |v: &[u32]| v.iter().filter(|n| **n > 0).count() as f64;
        (count(&self.fatal_hosts) * self.host_rate() + count(&self.fatal_sites) / self.n.site_years) / YEAR
    }

    /// Parts that the next failure is expected to lose, in parts per second.
    fn exposed(&self) -> f64 {
        let count = |v: &[u32]| v.iter().map(|n| f64::from(*n)).sum::<f64>();
        (count(&self.fatal_hosts) * self.host_rate() + count(&self.fatal_sites) / self.n.site_years) / YEAR
    }

    fn plan(&mut self) {
        self.epoch += 1;
        let present = self.hosts.iter().enumerate().fold(0, |m, (i, h)| m | u64::from(h.present) << i);
        let key = (present, self.hosts.iter().fold(0, |k, h| mix(k, h.id)));
        if let Some((desired, wanted)) = self.layouts.borrow().get(&key) {
            (self.desired, self.wanted) = (desired.clone(), wanted.clone());
            return;
        }
        let (n, per) = (self.n, self.n.hosts_per_site);
        let here = |h: usize| self.hosts[h].present;
        let row = |chosen: Vec<u16>| {
            let mut out = [NOBODY; 8];
            out[..chosen.len()].copy_from_slice(&chosen);
            out
        };
        self.desired = Arc::new(match self.rules.placement {
            Placement::Online => {
                let mut sites: Vec<Vec<(u64, u16)>> = (0..n.sites)
                    .map(|s| {
                        (s * per..(s + 1) * per).filter(|h| here(*h)).map(|h| (self.hosts[h].id, h as u16)).collect()
                    })
                    .filter(|s: &Vec<_>| !s.is_empty())
                    .collect();
                sites.iter_mut().for_each(|s| s.sort_unstable());
                sites.sort_unstable();
                let sites: Vec<Vec<u16>> = sites.into_iter().map(|s| s.into_iter().map(|(_, h)| h).collect()).collect();
                let all = |slot: &u64| if sites.is_empty() { vec![] } else { place(&sites, n.pieces, *slot) };
                self.slots.iter().map(|slot| row(all(slot))).collect()
            }
            Placement::Roster => {
                let sites: Vec<Vec<Option<u16>>> = (0..n.sites)
                    .map(|s| (s * per..(s + 1) * per).map(|h| here(h).then_some(h as u16)).collect())
                    .collect();
                self.slots.iter().map(|slot| row(place_on_roster(&sites, n.pieces, *slot))).collect()
            }
            Placement::Scattered => {
                let sites: Vec<Vec<(u64, u16)>> = (0..n.sites)
                    .map(|s| {
                        (s * per..(s + 1) * per).filter(|h| here(*h)).map(|h| (self.hosts[h].id, h as u16)).collect()
                    })
                    .collect();
                self.slots.iter().map(|slot| row(place_scattered(&sites, n.pieces, *slot))).collect()
            }
        });
        let mut wanted = vec![vec![0; n.parts.div_ceil(64)]; self.hosts.len()];
        for (part, hosts) in self.desired.iter().enumerate() {
            for h in hosts.iter().filter(|h| **h != NOBODY) {
                wanted[*h as usize][part / 64] |= 1 << (part % 64);
            }
        }
        self.wanted = Arc::new(wanted);
        let mut layouts = self.layouts.borrow_mut();
        if layouts.len() == 256 {
            layouts.clear();
        }
        layouts.insert(key, (self.desired.clone(), self.wanted.clone()));
    }

    /// Distinct pieces that would remain if `gone` were destroyed.
    fn distinct(&self, part: usize, keep: impl Fn(usize) -> bool) -> usize {
        let p = &self.holders[part];
        let kept = p.hosts().iter().zip(&p.piece).filter(|(h, _)| keep(**h as usize));
        if self.n.needed == 1 {
            return kept.count();
        }
        kept.fold(0u32, |seen, (_, piece)| seen | 1 << piece).count_ones() as usize
    }

    fn changed(&mut self, part: usize, was_short: bool) {
        let (hosts, sites) = self.fatal[part];
        for h in (0..64).filter(|h| hosts >> h & 1 == 1) {
            self.fatal_hosts[h] -= 1;
        }
        for s in (0..64).filter(|s| sites >> s & 1 == 1) {
            self.fatal_sites[s] -= 1;
        }
        let whole = self.distinct(part, |_| true);
        let (mut hosts, mut sites) = (0, 0);
        self.lost |= whole < self.n.needed;
        for i in 0..self.holders[part].len as usize {
            let h = self.holders[part].host[i] as usize;
            let s = self.site(h);
            if self.distinct(part, |o| o != h) < self.n.needed && hosts >> h & 1 == 0 {
                hosts |= 1 << h;
                self.fatal_hosts[h] += 1;
            }
            if sites >> s & 1 == 0 && self.distinct(part, |o| self.site(o) != s) < self.n.needed {
                sites |= 1 << s;
                self.fatal_sites[s] += 1;
            }
        }
        self.fatal[part] = (hosts, sites);
        self.short = self.short + usize::from(whole < self.n.pieces) - usize::from(was_short);
    }
    fn pieces_of(&self, part: usize, who: impl Fn(u16) -> bool) -> u32 {
        let p = &self.holders[part];
        p.hosts().iter().zip(&p.piece).filter(|(h, _)| who(**h)).fold(0, |seen, (_, piece)| seen | 1 << piece)
    }
    /// Whether a member chosen earlier for this part holds the same piece as `host`.
    fn repeated(&self, part: usize, host: usize) -> bool {
        if self.n.needed == 1 {
            return false;
        }
        let own = self.pieces_of(part, |h| h as usize == host);
        let earlier = self.desired[part].iter().take_while(|h| **h as usize != host);
        self.desired[part].contains(&(host as u16))
            && earlier.fold(0, |s, h| s | self.pieces_of(part, |o| o == *h)) & own != 0
    }
    fn is_short(&self, part: usize) -> bool {
        self.distinct(part, |_| true) < self.n.pieces
    }

    fn add(&mut self, part: usize, host: usize) {
        if self.holders[part].has(host) {
            if !self.repeated(part, host) {
                return;
            }
            self.remove(part, host);
        }
        if self.holders[part].len as usize == SLOTS {
            return;
        }
        let was = self.is_short(part);
        // A piece the chosen members lack, and if possible one that nobody has.
        let chosen = self.pieces_of(part, |h| self.desired[part].contains(&h));
        let all = self.pieces_of(part, |_| true);
        let lacking = |used: u32| (0..self.n.pieces as u8).find(|i| used >> i & 1 == 0);
        let piece = lacking(all | chosen).or_else(|| lacking(chosen)).unwrap_or(0);
        let p = &mut self.holders[part];
        (p.host[p.len as usize], p.piece[p.len as usize]) = (host as u16, piece);
        p.len += 1;
        self.hosts[host].held += 1;
        self.held[host][part / 64] |= 1 << (part % 64);
        self.stored += 1;
        self.copied += 1;
        self.note(part, host, true);
        self.changed(part, was);
    }
    fn remove(&mut self, part: usize, host: usize) {
        let Some(i) = self.holders[part].hosts().iter().position(|h| *h as usize == host) else { return };
        let was = self.is_short(part);
        let p = &mut self.holders[part];
        p.len -= 1;
        let last = p.len as usize;
        (p.host[i], p.piece[i]) = (p.host[last], p.piece[last]);
        self.hosts[host].held -= 1;
        self.held[host][part / 64] &= !(1 << (part % 64));
        self.stored -= 1;
        self.note(part, host, false);
        self.changed(part, was);
    }
    fn note(&mut self, part: usize, host: usize, stored: bool) {
        let hours = self.now / HOUR;
        if let Some(log) = &mut self.log {
            log.push(Change { hours, part, host, stored });
        }
    }

    /// Everyone learns of a new member list.
    fn announce(&mut self) {
        self.plan();
        for h in 0..self.hosts.len() {
            if self.hosts[h].up() {
                self.call(h, 0.);
            }
        }
    }
    /// Start a pass on `host` after it notices, unless one is coming.
    fn call(&mut self, h: usize, extra: f64) {
        let notice = PEER_TIMEOUT.as_secs_f64() + self.rng.unit() * PROBE + extra;
        if self.rules.urgent {
            if !self.hosts[h].waiting {
                self.begin(h, notice);
            }
        } else if !self.hosts[h].busy && !self.hosts[h].waiting {
            // Routine verification runs back to back with short rests.
            let routine = f64::from(self.hosts[h].held) * self.piece_bytes() / (self.n.disk * 1e6);
            let left = (self.rng.unit() * (routine + RECHECK) - RECHECK).max(0.);
            self.begin(h, notice + left);
        }
    }
    fn begin(&mut self, h: usize, after: f64) {
        let host = &mut self.hosts[h];
        host.turn += 1;
        (host.busy, host.waiting) = (false, true);
        self.schedule(after, h, Kind::Start);
    }
    fn stop(&mut self, h: usize) {
        let host = &mut self.hosts[h];
        host.turn += 1;
        (host.busy, host.waiting) = (false, false);
    }

    fn start(&mut self, h: usize) {
        let mut work: Vec<(u32, bool)> = vec![];
        let mut urgent: Vec<(u8, u32)> = vec![];
        let wanted = self.wanted.clone();
        let (held, wanted) = (&self.held[h], &wanted[h]);
        // An urgent pass leaves alone what it holds and should hold.
        let visit = held.iter().zip(wanted).map(|(h, w)| if self.rules.urgent { h & !w } else { *h });
        work.extend(parts(visit).map(|part| (part as u32, true)));
        let missing = parts(held.iter().zip(wanted).map(|(h, w)| w & !h));
        let repeated = parts(held.iter().zip(wanted).map(|(h, w)| if self.n.needed > 1 { h & w } else { 0 }));
        for part in missing.chain(repeated.filter(|p| self.repeated(*p, h))) {
            if self.rules.urgent {
                let live = self.distinct(part, |o| self.hosts[o].up() && !self.hosts[o].leaving);
                urgent.push((live as u8, part as u32));
            } else {
                work.push((part as u32, false));
            }
        }
        self.rng.shuffle(&mut work);
        if self.rules.urgent {
            self.rng.shuffle(&mut urgent);
            urgent.sort_by_key(|(live, _)| *live);
            work = urgent.into_iter().map(|(_, part)| (part, false)).chain(work).collect();
        }
        let epoch = self.epoch;
        let host = &mut self.hosts[h];
        (host.busy, host.waiting, host.next, host.retry) = (true, false, 0, false);
        host.plan = epoch;
        host.work = Arc::new(work);
        self.advance(h);
    }

    /// Walk the pass to its next change.
    fn advance(&mut self, h: usize) {
        let (net, disk) = (self.n.network * 1e6, self.n.disk * 1e6);
        let (copy, piece) = (self.part_bytes() / net, self.piece_bytes());
        let mut spent = 0.;
        let work = self.hosts[h].work.clone();
        // A pass keeps the plan it began with.
        let current = self.hosts[h].plan == self.epoch;
        while let Some(&(part, held)) = work.get(self.hosts[h].next) {
            self.hosts[h].next += 1;
            let p = part as usize;
            if !held {
                if self.holders[p].has(h) && !self.repeated(p, h) {
                    continue;
                }
                if self.distinct(p, |o| self.hosts[o].up()) < self.n.needed {
                    self.hosts[h].retry = true;
                    continue;
                }
                self.schedule(spent + copy, h, Kind::Copied(part));
                return;
            }
            if !self.rules.urgent {
                spent += piece / disk;
            }
            if current && !self.desired[p].contains(&(h as u16)) {
                if self.settled_elsewhere(p, h) {
                    self.schedule(spent + self.n.pieces as f64 * piece / net, h, Kind::Released(part));
                    return;
                }
                self.hosts[h].retry = true;
            }
        }
        self.schedule(spent, h, Kind::Finish);
    }
    /// A spare may go once its holder has seen this plan before and every chosen member holds the part under it.
    fn settled_elsewhere(&self, part: usize, h: usize) -> bool {
        self.hosts[h].settled == self.epoch
            && self.desired[part].iter().filter(|d| **d != NOBODY).all(|d| {
                let host = &self.hosts[*d as usize];
                host.up()
                    && host.settled == self.epoch
                    && self.holders[part].has(*d as usize)
                    && !self.repeated(part, *d as usize)
            })
    }

    fn leave(&mut self, h: usize) {
        self.stop(h);
        self.hosts[h].outage += 1;
        self.schedule(self.rules.grace_minutes * 60., h, Kind::Absent);
    }
    fn arrive(&mut self, h: usize) {
        self.hosts[h].outage += 1;
        if self.hosts[h].present || self.hosts[h].leaving {
            self.call(h, 0.);
        } else {
            self.hosts[h].present = true;
            self.announce();
        }
    }
    fn go_away(&mut self, h: usize) {
        self.hosts[h].away += 1;
        if self.hosts[h].away == 1 && !self.hosts[h].dead {
            self.leave(h);
        }
    }
    fn come_back(&mut self, h: usize) {
        self.hosts[h].away -= 1;
        if self.hosts[h].up() {
            self.arrive(h);
        }
    }

    /// Tell the others, who count this host out but can still read from it.
    fn give_notice(&mut self, h: usize) {
        if self.hosts[h].up() && !self.hosts[h].leaving {
            (self.hosts[h].leaving, self.hosts[h].present) = (true, false);
            self.hosts[h].outage += 1;
            self.announce();
        }
    }
    /// A host that gave notice goes once it has handed over everything.
    fn depart_if_done(&mut self, h: usize) {
        if self.hosts[h].leaving && !self.hosts[h].dead && self.hosts[h].held == 0 {
            self.stop(h);
            self.hosts[h].dead = true;
            self.schedule(self.n.replace_days * DAY, h, Kind::Replaced);
        }
    }

    fn destroy(&mut self, h: usize) {
        if self.hosts[h].dead {
            return;
        }
        self.destroyed += u64::from(self.hosts[h].held);
        let gone: Vec<usize> = parts(self.held[h].iter().copied()).collect();
        gone.into_iter().for_each(|part| self.remove(part, h));
        let was_up = self.hosts[h].up();
        self.hosts[h].dead = true;
        if was_up {
            self.leave(h);
        }
        self.schedule(self.n.replace_days * DAY, h, Kind::Replaced);
    }
    /// One permanent failure, of a host or of a whole site.
    fn fail(&mut self) {
        let hosts = self.hosts.len() as f64 * self.host_rate() / YEAR;
        if self.rng.unit() * self.total_rate() < hosts {
            let h = self.rng.below(self.hosts.len());
            self.destroy(h);
        } else {
            let s = self.rng.below(self.n.sites);
            for h in s * self.n.hosts_per_site..(s + 1) * self.n.hosts_per_site {
                self.destroy(h);
            }
        }
    }

    fn handle(&mut self, e: Event) {
        let h = e.who as usize;
        let site = |g: &Self| h * g.n.hosts_per_site..(h + 1) * g.n.hosts_per_site;
        match e.kind {
            Kind::Start | Kind::Copied(_) | Kind::Released(_) | Kind::Finish if self.hosts[h].turn != e.turn => {}
            Kind::Start => self.start(h),
            Kind::Copied(part) => {
                self.add(part as usize, h);
                self.advance(h);
            }
            Kind::Released(part) => {
                self.confirmed += self.n.pieces as u64;
                if self.hosts[h].plan == self.epoch && self.settled_elsewhere(part as usize, h) {
                    self.remove(part as usize, h);
                }
                self.depart_if_done(h);
                if !self.hosts[h].dead {
                    self.advance(h);
                }
            }
            Kind::Finish => {
                self.hosts[h].settled = self.hosts[h].plan;
                self.hosts[h].busy = false;
                if self.hosts[h].plan != self.epoch || self.hosts[h].retry {
                    let after = self.rng.unit() * PROBE + if self.hosts[h].plan == self.epoch { RECHECK } else { 0. };
                    self.begin(h, after);
                }
            }
            Kind::Absent => {
                if self.hosts[h].outage == e.turn && !self.hosts[h].up() && self.hosts[h].present {
                    self.hosts[h].present = false;
                    self.announce();
                }
            }
            Kind::LeaveDue => {
                self.give_notice(h);
                self.due(h, Kind::LeaveDue, self.n.announced / self.n.host_years);
            }
            Kind::RebootDue => {
                self.go_away(h);
                let back = self.exp(self.n.reboot_minutes * 60.);
                self.schedule(back, h, Kind::Back);
            }
            Kind::Back => {
                self.come_back(h);
                self.due(h, Kind::RebootDue, self.n.reboots_per_year);
            }
            Kind::Replaced => {
                self.hosts[h].id = self.rng.next_u64();
                (self.hosts[h].dead, self.hosts[h].leaving) = (false, false);
                (self.hosts[h].plan, self.hosts[h].settled) = (0, 0);
                if self.hosts[h].up() {
                    self.arrive(h);
                }
            }
            Kind::SiteOutageDue => {
                site(self).for_each(|h| self.go_away(h));
                let back = self.exp(self.n.site_outage_hours * HOUR);
                self.schedule(back, h, Kind::SiteBack);
            }
            Kind::SiteBack => {
                site(self).for_each(|h| self.come_back(h));
                self.due(h, Kind::SiteOutageDue, self.n.site_outages_per_year);
            }
        }
    }

    fn step(&mut self) {
        let e = self.queue.pop().expect("a group always has a next event");
        self.now = e.at;
        self.handle(e);
    }
    fn next_at(&self) -> f64 {
        self.queue.peek().map_or(f64::INFINITY, |e| e.at)
    }

    /// Expected losses, and parts lost, from here until every part is whole. Failures are `boost` times as frequent as they are until
    /// there have been more than a loss needs, since they would otherwise outrun the repair.
    fn risk(mut self, mut boost: f64) -> [f64; 2] {
        let mut frequent = self.n.pieces - self.n.needed;
        let (rate, until) = (self.total_rate(), self.now + 90. * DAY);
        let (mut weight, mut sum) = (1., [0.; 2]);
        let mut failure = self.now + self.exp(1. / (rate * boost));
        while self.short > 0 && !self.lost && self.now < until {
            let at = failure.min(self.next_at());
            let span = at - self.now;
            // The weight falls while the boosted failures do not come.
            let drift = rate * (boost - 1.);
            let area = if drift * span < 1e-9 { span } else { (drift * span).exp_m1() / drift };
            sum[0] += self.fatal_rate() * weight * area;
            sum[1] += self.exposed() * weight * area;
            weight *= (drift * span).exp();
            if at == failure {
                self.now = at;
                weight /= boost;
                self.fail();
                frequent = frequent.saturating_sub(1);
                if frequent == 0 {
                    boost = 1.;
                }
                failure = self.now + self.exp(1. / (rate * boost));
            } else {
                self.step();
            }
        }
        sum
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    risk: f64,
    parts: f64,
    seen: u64,
    repairs: u64,
    repair_time: f64,
    stored: f64,
    destroyed: u64,
    copied: u64,
    confirmed: u64,
}

fn history(n: Network, rules: Rules, seed: u64, years: f64, forks: u64) -> Tally {
    let mut t = Tally::default();
    let mut seeds = Rng::new(mix(seed, 7));
    let mut g = Group::new(n, rules, seeds.next_u64());
    let (rate, end) = (g.total_rate(), years * YEAR);
    let mut failure = g.exp(1. / rate);
    // Aim for about one more failure in each repair.
    let mut usual = 6. * HOUR;
    let mut broken: Option<f64> = None;
    while g.now < end {
        let (from, stored, at) = (g.now, g.stored, failure.min(g.next_at()).min(end));
        t.stored += (at - from) * stored as f64;
        if at == end {
            break;
        }
        if at == failure {
            g.now = at;
            let whole = g.short == 0;
            g.fail();
            if whole && g.short > 0 && !g.lost && forks > 0 {
                let boost = ((n.pieces - n.needed) as f64 - 0.8).max(0.5) / (rate * usual);
                let boost = boost.max(1.);
                for _ in 0..forks {
                    let [any, parts] = g.fork(seeds.next_u64()).risk(boost);
                    t.risk += any / forks as f64;
                    t.parts += parts / forks as f64;
                }
            }
            failure = g.now + g.exp(1. / rate);
        } else {
            g.step();
        }
        if g.lost {
            t.seen += 1;
            (t.destroyed, t.copied, t.confirmed) =
                (t.destroyed + g.destroyed, t.copied + g.copied, t.confirmed + g.confirmed);
            let now = g.now;
            g = Group::new(n, rules, seeds.next_u64());
            g.queue = g.queue.into_iter().map(|e| Event { at: e.at + now, ..e }).collect();
            g.now = now;
            broken = None;
        }
        match broken {
            None if g.short > 0 => broken = Some(g.now),
            Some(since) if g.short == 0 => {
                broken = None;
                t.repairs += 1;
                t.repair_time += g.now - since;
                usual += (g.now - since - usual) / (t.repairs as f64 + 1.);
            }
            _ => {}
        }
    }
    (t.destroyed, t.copied, t.confirmed) = (t.destroyed + g.destroyed, t.copied + g.copied, t.confirmed + g.confirmed);
    t
}

/// How much to simulate. More of any of these narrows the error.
#[derive(clap::Args, Clone, Copy, Debug)]
pub struct Effort {
    /// Separate histories.
    #[arg(long, default_value_t = 8)]
    pub runs: u64,
    /// Length of each history.
    #[arg(long, default_value_t = 2.)]
    pub years: f64,
    /// Weighted futures from each failure.
    #[arg(long, default_value_t = 20)]
    pub forks: u64,
}
impl Default for Effort {
    fn default() -> Self {
        Self { runs: 8, years: 2., forks: 20 }
    }
}

/// Expected losses a year and what repair costs.
pub fn survival(seed: u64, n: Network, rules: Rules, effort: Effort) -> Survival {
    let Effort { runs, years, forks } = effort;
    assert!(runs > 1);
    let all: Vec<Tally> = (0..runs).map(|r| history(n, rules, mix(seed, r), years, forks)).collect();
    let (count, span) = (runs as f64, runs as f64 * years);
    let mean = all.iter().map(|t| t.risk / years).sum::<f64>() / count;
    let spread = all.iter().map(|t| (t.risk / years - mean).powi(2)).sum::<f64>() / (count - 1.);
    let sum = |f: fn(&Tally) -> f64| all.iter().map(f).sum::<f64>();
    let piece = n.terabytes / n.parts as f64 / n.needed as f64;
    Survival {
        rules,
        network: n,
        storage: n.pieces as f64 / n.needed as f64,
        storage_seen: sum(|t| t.stored) / (span * YEAR) / n.parts as f64 / n.needed as f64,
        loss_per_year: mean,
        error: (spread / count).sqrt(),
        lost_gb: sum(|t| t.parts) / span * n.terabytes * 1000. / n.parts as f64,
        repair_hours: sum(|t| t.repair_time) / sum(|t| t.repairs as f64).max(1.) / HOUR,
        destroyed_tb: sum(|t| t.destroyed as f64) * piece / span,
        copied_tb: sum(|t| t.copied as f64) * piece / span,
        confirmed_tb: sum(|t| t.confirmed as f64) * piece / span,
        seen: all.iter().map(|t| t.seen).sum(),
        years: span,
    }
}

/// One run without chance outages, for drawing.
#[derive(Serialize)]
pub struct Story {
    pub hosts_per_site: usize,
    pub sites: usize,
    pub parts: usize,
    pub pieces: usize,
    /// Host and hour of each loss, or of the notice.
    pub events: Vec<(usize, f64)>,
    /// Holders of each part at the start.
    pub start: Vec<Vec<u16>>,
    pub changes: Vec<Change>,
    /// When every part was whole again, or the host had left.
    pub hours: f64,
}

fn story(n: Network, rules: Rules, seed: u64, events: &[(usize, f64)], notice: bool) -> Story {
    let n = Network { reboots_per_year: 0., site_outages_per_year: 0., replace_days: 3650., ..n };
    let mut g = Group::new(n, rules, seed);
    let start = g.holders.iter().map(|p| p.hosts().to_vec()).collect();
    g.log = Some(vec![]);
    for (host, hour) in events {
        while g.next_at() < hour * HOUR {
            g.step();
        }
        g.now = hour * HOUR;
        if notice {
            g.give_notice(*host);
        } else {
            g.destroy(*host);
        }
    }
    let full = (n.parts * n.pieces) as u64;
    let mut whole = None;
    while g.short > 0 || g.stored > full || (notice && !g.hosts[events[0].0].dead) {
        g.step();
        assert!(g.now < 90. * DAY && !g.lost, "the story does not end");
        if g.short == 0 && whole.is_none() {
            whole = Some(g.now / HOUR);
        }
    }
    let hours = if notice { g.now / HOUR } else { whole.unwrap_or(g.now / HOUR) };
    Story {
        hosts_per_site: n.hosts_per_site,
        sites: n.sites,
        parts: n.parts,
        pieces: n.pieces,
        events: events.to_vec(),
        start,
        changes: g.log.unwrap(),
        hours,
    }
}
/// Hosts lost at the given hours, and the repair.
pub fn losses(n: Network, rules: Rules, seed: u64, events: &[(usize, f64)]) -> Story {
    story(n, rules, seed, events, false)
}
/// One host that gives notice and leaves when its data is safe elsewhere.
pub fn departure(n: Network, rules: Rules, seed: u64, host: usize) -> Story {
    story(n, rules, seed, &[(host, 0.)], true)
}
