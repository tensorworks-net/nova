//! Get the ranges of one file from several peers at once. Lanes take the next range from a shared board, so each
//! moves as fast as its peer. A range that lags far behind the others is asked for again elsewhere.
use crate::{
    files::{Hash, RANGE_BYTES},
    net::{Endpoint, Fetcher},
    transfers::{check_cancel, DownloadCancel, DOWNLOAD_CANCELLED},
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Two lanes start. Ranges that take less than `QUICK` open more of them, up to `LANES`. On a slower line another
/// lane has to pay off: it does where distance or loss holds each connection back, but not where the line is full.
const LANES: usize = 4;
const MOST: usize = 8;
const QUICK: Duration = Duration::from_secs(4);
const GAIN: f64 = 1.1;
/// One lane less, before its share gets too small for the peers' patience.
const CRAWL: Duration = Duration::from_secs(60);
/// Ranges that may be ahead of the one the file needs next.
const WINDOW: u64 = 12;
/// A peer is slow if a range takes it this many times as long as the fastest one. Then a second peer is asked.
const LAG: u32 = 3;
const MIN_LAG: Duration = Duration::from_secs(1);
const FIRST_LAG: Duration = Duration::from_secs(10);
/// How long to wait for peers that delivered before, and for ones that have only failed so far.
const PATIENCE: Duration = Duration::from_secs(20);
const DOUBT: Duration = Duration::from_secs(10);
const DOUBTS: u32 = 3;
const REFRESH: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(100);

pub(crate) enum Event {
    Started,
    Received(bool),
    /// The offset is the end of what is saved.
    Saved,
}

/// The peer that a fetcher waits for.
pub(crate) type Asking = Arc<Mutex<Option<Endpoint>>>;

struct Try {
    lane: usize,
    cancel: DownloadCancel,
    asking: Asking,
}

struct Flight {
    since: Instant,
    tries: Vec<Try>,
    /// One second try is enough.
    doubled: bool,
}

struct Job {
    offset: u64,
    cancel: DownloadCancel,
    /// The peer that lags with this range.
    avoid: Option<Endpoint>,
    /// Get it in pieces, of which these are verified already.
    pieces: Option<Vec<u8>>,
    known: usize,
}

/// Ranges that arrived since the number of lanes last changed.
struct Trial {
    since: Instant,
    ranges: usize,
}

#[derive(Default)]
struct Board {
    /// The first range that nobody has asked for.
    next: u64,
    saved: u64,
    flying: BTreeMap<u64, Flight>,
    ready: BTreeMap<u64, Vec<u8>>,
    /// Failed ranges and when to ask for them again.
    again: BTreeMap<u64, Instant>,
    /// The start of ranges whose connection broke.
    begun: BTreeMap<u64, Vec<u8>>,
    /// The last range broke off, so ask for the next in pieces too.
    rough: bool,
    lanes: usize,
    trial: Option<Trial>,
    /// The number of lanes that has done best, and its ranges a second.
    best: Option<(usize, f64)>,
    busy: usize,
    /// How long a range takes each peer.
    pace: HashMap<Endpoint, Duration>,
    peers: Vec<Endpoint>,
    refreshed: Option<Instant>,
    /// Peers that some lane has started with.
    tried: HashSet<Endpoint>,
    /// Peers that failed.
    behind: HashSet<Endpoint>,
    delivered: bool,
    /// A peer broke off, so the range may turn up again.
    trouble: bool,
    /// The first failure since a range last arrived, and the number of them.
    stuck: Option<(Instant, u32)>,
    failed: Option<String>,
}

impl Board {
    /// Adjust the number of lanes to a range that took this long.
    fn tune(&mut self, took: Duration) {
        let lanes = self.lanes;
        if took < QUICK {
            self.lanes = lanes.max((lanes + 1).min(LANES));
            self.trial = None;
        } else if took > CRAWL {
            self.lanes = (lanes - 1).max(1);
            self.best = Some((self.lanes, f64::MAX));
        } else {
            let trial = self.trial.get_or_insert_with(|| Trial { since: Instant::now() - took, ranges: 0 });
            trial.ranges += 1;
            if trial.ranges < lanes {
                return;
            }
            let rate = trial.ranges as f64 / trial.since.elapsed().as_secs_f64();
            match self.best {
                Some((n, best)) if rate < best * GAIN => self.lanes = n,
                _ => {
                    self.best = Some((lanes, rate));
                    self.lanes = (lanes + 1).min(MOST);
                }
            }
            // Ranges of the last trial still arrive during the next one.
            self.trial = Some(Trial { since: Instant::now(), ranges: 0 });
        }
    }

    fn lag(&self) -> Duration {
        self.pace.values().min().map_or(FIRST_LAG, |t| (*t * LAG).max(MIN_LAG))
    }

    fn measure(&mut self, peer: Endpoint, took: Duration) {
        self.pace.entry(peer).and_modify(|t| *t = (*t * 3 + took) / 4).or_insert(took);
    }

    /// Whom to ask last.
    fn last_resort(&self) -> HashSet<Endpoint> {
        let lag = self.lag();
        let slow = self.pace.iter().filter(|(_, t)| **t > lag).map(|(p, _)| *p);
        slow.chain(self.behind.iter().copied()).collect()
    }

    fn choose(&mut self, size: u64) -> Option<(u64, Option<Endpoint>)> {
        let now = Instant::now();
        if let Some(offset) = self.again.iter().find(|(_, at)| **at <= now).map(|(o, _)| *o) {
            self.again.remove(&offset);
            return Some((offset, None));
        }
        if self.next < size && self.next < self.saved + WINDOW * RANGE_BYTES {
            let offset = self.next;
            self.next += RANGE_BYTES;
            return Some((offset, None));
        }
        self.late()
    }

    /// A range to ask for a second time, and the peer that lags with it.
    fn late(&mut self) -> Option<(u64, Option<Endpoint>)> {
        let lag = self.lag();
        let late = |f: &&mut Flight| !f.doubled && f.since.elapsed() > lag;
        let (offset, flight) = self.flying.iter_mut().find(|(_, f)| late(f))?;
        let peer = (*flight.tries.first()?.asking.lock().unwrap())?;
        if !self.peers.iter().any(|p| *p != peer) {
            return None;
        }
        flight.doubled = true;
        Some((*offset, Some(peer)))
    }
}

pub(crate) struct Lanes<'a> {
    pub root: &'a Hash,
    pub size: u64,
    pub cancel: &'a DownloadCancel,
    /// Who is online now, the nearest first.
    pub peers: &'a (dyn Fn() -> Vec<Endpoint> + Sync),
    pub fetcher: &'a (dyn Fn(Vec<Endpoint>) -> Fetcher + Sync),
    pub update: &'a (dyn Fn(u64, Event) + Sync),
}

struct Running<'a> {
    lanes: &'a Lanes<'a>,
    wait_for_peers: bool,
    stop: DownloadCancel,
    board: Mutex<Board>,
    changed: Condvar,
}

impl Lanes<'_> {
    /// Pass on every range from `start` in order.
    pub fn run(
        &self,
        start: u64,
        wait_for_peers: bool,
        mut save: impl FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let ranges = (self.size - start).div_ceil(RANGE_BYTES) as usize;
        let board = Board { next: start, saved: start, lanes: 2, ..Default::default() };
        let run = Running {
            lanes: self,
            wait_for_peers,
            stop: self.cancel.child_token(),
            board: board.into(),
            changed: Condvar::new(),
        };
        std::thread::scope(|scope| {
            // A single range may need a second try.
            for lane in 0..MOST.min(ranges + 1).min(ranges * MOST) {
                let run = &run;
                scope.spawn(move || run.work(lane));
            }
            let result = run.collect(&mut save);
            run.stop.cancel();
            run.changed.notify_all();
            result
        })
    }
}

impl Running<'_> {
    fn pause<'b>(&'b self, board: MutexGuard<'b, Board>) -> MutexGuard<'b, Board> {
        self.changed.wait_timeout(board, TICK).unwrap().0
    }

    fn collect(&self, save: &mut impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
        let mut board = self.board.lock().unwrap();
        while board.saved < self.lanes.size {
            check_cancel(self.lanes.cancel)?;
            let at = board.saved;
            let Some(bytes) = board.ready.remove(&at) else {
                // Keep what still arrives ahead of a missing range.
                if !board.flying.contains_key(&at) {
                    if let Some(e) = board.failed.take() {
                        return Err(e);
                    }
                }
                board = self.pause(board);
                continue;
            };
            drop(board);
            save(&bytes)?;
            let end = at + bytes.len() as u64;
            (self.lanes.update)(end, Event::Saved);
            board = self.board.lock().unwrap();
            board.saved = end;
            self.changed.notify_all();
        }
        Ok(())
    }

    fn work(&self, lane: usize) {
        let mut source = (self.lanes.fetcher)(vec![]);
        let (mut known, mut last) = (None, None);
        while let Some(mut job) = self.take(lane, &mut source, &mut known, last) {
            source.cancel_with(&job.cancel);
            source.last_source = None;
            let begun = Instant::now();
            let (root, size) = (self.lanes.root, self.lanes.size);
            let whole = |s: &mut Fetcher| s.chunk(root, size, job.offset).map(|(_, data)| data);
            let result = match (&mut job.pieces, job.avoid) {
                (Some(have), _) => source.pieces(root, size, job.offset, have).map(|_| std::mem::take(have)),
                (None, Some(peer)) => source.without(peer, whole),
                (None, None) => whole(&mut source),
            };
            last = source.last_source.or(last);
            if begun.elapsed() > QUICK {
                // Perhaps this peer is slow and one that nobody has asked is not.
                (known, last) = (None, last.filter(|_| !self.untried()));
            }
            self.finish(lane, job, result, begun.elapsed(), &source);
        }
    }

    fn untried(&self) -> bool {
        let board = self.board.lock().unwrap();
        board.peers.iter().any(|p| !board.tried.contains(p))
    }

    fn take(
        &self,
        lane: usize,
        source: &mut Fetcher,
        known: &mut Option<Instant>,
        last: Option<Endpoint>,
    ) -> Option<Job> {
        let mut board = self.board.lock().unwrap();
        let (offset, avoid) = loop {
            if self.stop.is_cancelled() || board.failed.is_some() || board.saved >= self.lanes.size {
                return None;
            }
            if board.busy < board.lanes {
                if let Some(found) = board.choose(self.lanes.size) {
                    break found;
                }
            } else if !board.pace.is_empty() {
                // All lanes may be stuck while another peer delivers.
                if let Some(found) = board.late() {
                    break found;
                }
            }
            board = self.pause(board);
        };
        if board.refreshed.is_none_or(|t| t.elapsed() > REFRESH) {
            board.peers = (self.lanes.peers)();
            board.refreshed = Some(Instant::now());
        }
        if *known != board.refreshed {
            // Lanes start with different peers, then stay with one that delivers.
            let fresh = || board.peers.iter().find(|p| !board.tried.contains(p)).copied();
            let first = last.or_else(fresh);
            board.tried.extend(first);
            source.replace_sources(&board.peers, lane, first, &board.behind);
            if first.is_none() {
                source.defer(&board.peers.iter().filter(|p| !board.pace.contains_key(p)).copied().collect());
            }
            *known = board.refreshed;
        }
        source.defer(&board.last_resort());
        let cancel = self.stop.child_token();
        *source.asking.lock().unwrap() = None;
        let attempt = Try { lane, cancel: cancel.clone(), asking: source.asking.clone() };
        let first = avoid.is_none();
        let pieces = if first { board.begun.remove(&offset).or(board.rough.then(Vec::new)) } else { None };
        let known = pieces.as_ref().map_or(0, Vec::len);
        board
            .flying
            .entry(offset)
            .or_insert_with(|| Flight { since: Instant::now(), tries: vec![], doubled: false })
            .tries
            .push(attempt);
        board.busy += 1;
        drop(board);
        if first {
            (self.lanes.update)(offset, Event::Started);
        }
        Some(Job { offset, cancel, avoid, pieces, known })
    }

    fn finish(&self, lane: usize, job: Job, result: Result<Vec<u8>, String>, took: Duration, source: &Fetcher) {
        let mut board = self.board.lock().unwrap();
        board.busy -= 1;
        for peer in &source.failed {
            board.pace.remove(peer);
            board.behind.insert(*peer);
        }
        let event = match (board.flying.remove(&job.offset), result) {
            // Another lane was faster.
            (None, _) => None,
            (Some(flight), Ok(bytes)) => {
                for other in flight.tries.iter().filter(|t| t.lane != lane) {
                    other.cancel.cancel();
                    // It would have taken still longer.
                    let peer = *other.asking.lock().unwrap();
                    if let Some(peer) = peer.filter(|p| Some(*p) != source.last_source) {
                        board.measure(peer, flight.since.elapsed().max(took * (LAG + 1)));
                    }
                }
                if let Some(peer) = source.last_source {
                    board.behind.remove(&peer);
                    board.measure(peer, took);
                    board.delivered = true;
                }
                board.tune(took);
                board.stuck = None;
                board.rough = false;
                board.begun.remove(&job.offset);
                board.ready.insert(job.offset, bytes);
                Some(Event::Received(true))
            }
            (Some(mut flight), Err(error)) => {
                flight.tries.retain(|t| t.lane != lane);
                board.trouble |= !source.failed.is_empty();
                board.rough |= !source.failed.is_empty();
                if let Some(have) = job.pieces.filter(|have| !have.is_empty()) {
                    if have.len() > job.known {
                        board.delivered = true;
                        board.stuck = None;
                    }
                    board.begun.insert(job.offset, have);
                }
                if flight.tries.is_empty() {
                    self.postpone(&mut board, job.offset, error);
                    Some(Event::Received(false))
                } else {
                    board.flying.insert(job.offset, flight);
                    None
                }
            }
        };
        drop(board);
        if let Some(event) = event {
            (self.lanes.update)(job.offset, event);
        }
        self.changed.notify_all();
    }

    fn postpone(&self, board: &mut Board, offset: u64, error: String) {
        let now = Instant::now();
        let (since, failures) = board.stuck.unwrap_or((now, 0));
        board.stuck = Some((since, failures + 1));
        let patience = match (board.trouble, board.delivered) {
            // Everyone answered that they do not have it.
            (false, _) => Duration::ZERO,
            (true, false) => DOUBT,
            (true, true) => PATIENCE,
        };
        // Interactive transfers keep the verified ranges in the bounded window.
        // Retry the holes with fresh peers, without restarting the whole file.
        if self.wait_for_peers && !self.stop.is_cancelled() {
            board.again.insert(offset, now + Duration::from_secs(1 << failures.min(4)));
            board.refreshed = None;
            return;
        }
        if now - since >= patience && (patience.is_zero() || failures + 1 >= DOUBTS) {
            board.failed = Some(if self.stop.is_cancelled() { DOWNLOAD_CANCELLED.into() } else { error });
            return;
        }
        board.again.insert(offset, now + Duration::from_millis(250 << failures.min(3)));
        // Peers that restarted have new endpoints.
        board.refreshed = None;
    }
}

#[cfg(test)]
mod tests;
