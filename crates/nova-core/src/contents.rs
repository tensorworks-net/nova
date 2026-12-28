//! Read any part of a file without downloading the rest. Every byte is verified, and none is fetched twice.
use crate::{
    access::Reader,
    bridges::Provider,
    entry::Source,
    extensions,
    files::{parse_hash, verified_part, Hash, RANGE_BYTES},
    lanes::Asking,
    net::{Endpoint, Fetcher},
    protocol::err,
    torrent::{
        ledger,
        pieces::{Client, Download, Swarm},
    },
    DownloadCancel, FileEntry, FolderFile, Hit, Nova, BITTORRENT, DOWNLOAD_CANCELLED,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The smallest part to ask for. A database page or a file header needs little.
const PART: u64 = 128 * 1024;
/// Proofs cover groups of this size.
const GROUP: u64 = 16 * 1024;
/// How many parts are on their way at a time, and how far to read ahead.
const LANES: usize = 4;
const AHEAD: u64 = 6 * RANGE_BYTES;
/// Pauses between attempts, and how long a part that no peer has is left alone.
const PAUSES: [Duration; 2] = [Duration::from_millis(700), Duration::from_secs(3)];
const REST: Duration = Duration::from_secs(5);
/// If a peer takes longer than this for a part, a second one is asked too: at first, and at the least after that.
const LEAST_LAG: Duration = Duration::from_millis(150);
/// It lags if it takes this many times as long as usual.
const LAG: u32 = 3;
const GONE: &str = "No peer has this file right now.";
/// Leave this much of the drive free, and look every so often.
const SPARE: u64 = 1024 * RANGE_BYTES;
const CHECK: u64 = 32 * RANGE_BYTES;
/// The longest read at once.
pub const MAX_READ: u64 = 16 * RANGE_BYTES;

/// What has arrived, in the order that it did.
#[derive(Default)]
struct Kept {
    file: Option<std::fs::File>,
    /// Start in the file: length and place in the temporary file.
    parts: BTreeMap<u64, (u64, u64)>,
    end: u64,
}

impl Kept {
    /// The kept bytes around a position, and their place in the temporary file.
    fn at(&self, position: u64) -> Option<(u64, u64)> {
        let (&start, &(len, place)) = self.parts.range(..=position).next_back()?;
        let skip = position - start;
        (skip < len).then(|| (len - skip, place + skip))
    }

    /// The first gap in a range.
    fn gap(&self, range: &Range<u64>) -> Option<Range<u64>> {
        let mut start = range.start;
        while start < range.end {
            match self.at(start) {
                Some((len, _)) => start += len,
                None => {
                    let next = self.parts.range(start..).next().map_or(range.end, |(&next, _)| next.min(range.end));
                    return Some(start..next);
                }
            }
        }
        None
    }

    fn add(&mut self, dir: &std::path::Path, start: u64, bytes: &[u8]) -> Result<(), String> {
        let whole = start..start + bytes.len() as u64;
        while let Some(gap) = self.gap(&whole) {
            let part = &bytes[(gap.start - start) as usize..(gap.end - start) as usize];
            if self.file.is_none() {
                self.file = Some(tempfile::tempfile_in(dir).map_err(err)?);
            }
            if self.end / CHECK != (self.end + part.len() as u64) / CHECK
                && crate::drive::free_space(dir).is_some_and(|free| free < SPARE)
            {
                return Err("There is too little free space for the rest of this preview.".into());
            }
            positioned_io::WriteAt::write_all_at(self.file.as_mut().unwrap(), self.end, part).map_err(err)?;
            self.parts.insert(gap.start, (part.len() as u64, self.end));
            self.end += part.len() as u64;
        }
        Ok(())
    }

    fn read(&self, range: &Range<u64>) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; (range.end - range.start) as usize];
        let mut done = 0;
        while done < bytes.len() {
            let (len, place) = self.at(range.start + done as u64).ok_or("Missing part")?;
            let end = bytes.len().min(done + len as usize);
            let file = self.file.as_ref().ok_or("Missing part")?;
            positioned_io::ReadAt::read_exact_at(file, place, &mut bytes[done..end]).map_err(err)?;
            done = end;
        }
        Ok(bytes)
    }
}

/// One request for a part.
struct Try {
    id: u64,
    cancel: DownloadCancel,
    /// Whom it asks, in this order, and who has to answer now.
    peers: Vec<Endpoint>,
    asking: Asking,
}

impl Try {
    /// The peers that did not have the part, and the one that has to answer now.
    fn asked(&self) -> &[Endpoint] {
        let asking = *self.asking.lock().unwrap();
        let place = asking.and_then(|peer| self.peers.iter().position(|p| *p == peer));
        &self.peers[..place.map_or(0, |i| i + 1)]
    }
}

/// A part on its way.
struct Flight {
    part: Range<u64>,
    /// When it was last asked for.
    since: Instant,
    tries: Vec<Try>,
    downloading: bool,
    /// Peers that lag with it or do not have it.
    asked: HashSet<Endpoint>,
}

/// A part that did not arrive.
struct Failure {
    times: usize,
    /// When to ask again.
    until: Instant,
    error: String,
}

/// What reading showed about peers. The next file starts with that.
#[derive(Clone, Default)]
pub(crate) struct Peers {
    /// The one that delivered last, and those that lagged or broke off.
    source: Option<Endpoint>,
    behind: HashSet<Endpoint>,
    /// How long the smallest part takes.
    pace: Option<Duration>,
}

#[derive(Default)]
struct Board {
    kept: Kept,
    flights: Vec<Flight>,
    requests: u64,
    failed: HashMap<u64, Failure>,
    /// Where recent reads ended, and how much was read up to there without a jump.
    runs: Vec<(u64, u64)>,
    ahead: Range<u64>,
    /// Connections that are not in use.
    idle: Vec<Fetcher>,
    peers: Peers,
    /// The peers do not have this file as such, but as pieces of its torrent.
    by_piece: bool,
}

impl Board {
    fn lag(&self, part: &Range<u64>) -> Duration {
        let long = parts(part);
        self.peers.pace.map_or(LEAST_LAG * long, |pace| (pace * LAG * long).max(LEAST_LAG))
    }

    fn flight(&self, part: &Range<u64>) -> Option<usize> {
        self.flights.iter().position(|f| f.part.start < part.end && part.start < f.part.end)
    }
}

/// How many of the smallest parts this is.
fn parts(part: &Range<u64>) -> u32 {
    (part.end - part.start).div_ceil(PART).max(1) as u32
}

struct Shared {
    node: Nova,
    file: FileEntry,
    root: std::sync::OnceLock<Hash>,
    version: Option<Hash>,
    reader: Reader,
    torrent: Mutex<Option<Download>>,
    swarm: Mutex<Option<Client>>,
    cancel: DownloadCancel,
    board: Mutex<Board>,
    changed: Condvar,
}

/// One file, read in parts.
pub struct Contents(Arc<Shared>);

impl Drop for Contents {
    fn drop(&mut self) {
        self.close();
    }
}

impl Nova {
    /// Read a file, or a file of a folder, in parts.
    pub fn contents(&self, hit: &Hit, member: Option<&FolderFile>) -> Result<Contents, String> {
        let file = match member {
            Some(member) => hit.file.member(member),
            None if hit.file.is_folder() => return Err("Choose a file of this folder.".into()),
            None if hit.file.index().is_some() => return Err("This entry is another index.".into()),
            None => hit.file.clone(),
        };
        if file.size > crate::protocol::MAX_FILE_SIZE {
            return Err("File too large".into());
        }
        let node = self.of(&hit.index_id);
        let reader = if file.plain.is_some() { node.record_reader(hit)? } else { Reader::Plain };
        if !reader.readable() {
            return Err(crate::access::NO_KEY.into());
        }
        let root = file.root.as_deref().map(|r| parse_hash(r).ok_or("Invalid file root")).transpose()?;
        let root = root.or_else(|| node.torrent_copy(&file));
        let peers = node.seen.lock().unwrap().clone();
        let shared = Shared {
            version: hit.version.as_deref().and_then(parse_hash),
            torrent: Mutex::default(),
            swarm: Mutex::default(),
            cancel: DownloadCancel::new(),
            board: Mutex::new(Board { peers, ..Default::default() }),
            changed: Condvar::new(),
            node,
            file,
            root: root.map(Into::into).unwrap_or_default(),
            reader,
        };
        if shared.root.get().is_none() && shared.torrent().is_none() {
            return Err("This file has to be downloaded first.".into());
        }
        Ok(Contents(Arc::new(shared)))
    }
}

impl Contents {
    pub fn size(&self) -> u64 {
        self.0.file.size
    }

    /// End reads that wait for peers. Nothing more is fetched.
    pub fn close(&self) {
        self.0.cancel.cancel();
        self.0.changed.notify_all();
    }

    /// Begin to fetch the part at this place, without waiting for it.
    pub fn begin(&self, start: u64) {
        let mut board = self.0.board.lock().unwrap();
        let range = start..self.size().min(start + PART);
        let gap = board.kept.gap(&range).filter(|_| start < range.end && !self.0.is_stored());
        let unit = gap.and_then(|gap| self.0.unit(&board, &gap).ok());
        if let Some(unit) = unit.filter(|unit| board.flights.len() < LANES && board.flight(unit).is_none()) {
            self.0.launch(&mut board, unit);
        }
    }

    /// How much is on this device.
    pub fn loaded(&self) -> u64 {
        if self.0.is_stored() {
            return self.size();
        }
        self.0.board.lock().unwrap().kept.end
    }

    /// Read up to `len` bytes, fewer at the end of the file. Waits for peers.
    pub fn read(&self, start: u64, len: u64) -> Result<Vec<u8>, String> {
        self.read_with(start, len, Some(u64::MAX))
    }

    /// The same, for a reader that may not go on after `limit` yet. Nothing is fetched ahead of time from there on.
    pub fn read_up_to(&self, start: u64, len: u64, limit: u64) -> Result<Vec<u8>, String> {
        self.read_with(start, len, Some(limit))
    }

    /// Read without asking anybody for it. Waits until other reads have brought it.
    pub fn read_arrived(&self, start: u64, len: u64) -> Result<Vec<u8>, String> {
        self.read_with(start, len, None)
    }

    fn read_with(&self, start: u64, len: u64, limit: Option<u64>) -> Result<Vec<u8>, String> {
        let size = self.size();
        let range = start.min(size)..start.saturating_add(len.min(MAX_READ)).min(size);
        if range.is_empty() {
            return Ok(vec![]);
        }
        let mut bytes = match self.0.stored(&range) {
            Some(bytes) => bytes,
            None => self.0.collect(&range, limit)?,
        };
        if let (Some(plain), Reader::Key(cipher)) = (&self.0.file.plain, &self.0.reader) {
            cipher.open_part(&parse_hash(plain).ok_or("Bad file hash")?, range.start, &mut bytes);
        }
        Ok(bytes)
    }
}

impl Shared {
    fn active(&self) -> Option<crate::torrent::Preview> {
        self.node.bridge.preview(&self.torrent()?)
    }

    fn torrent(&self) -> Option<crate::entry::TorrentSource> {
        Source::from_json(self.file.source.as_ref()?).ok()?.torrent().cloned()
    }

    fn is_stored(&self) -> bool {
        self.root.get().is_some_and(|root| self.node.files.has(root))
    }

    /// Read a file that is complete on this device.
    fn stored(&self, range: &Range<u64>) -> Option<Vec<u8>> {
        let root = self.root.get().copied().filter(|_| self.is_stored())?;
        let mut bytes = Vec::with_capacity((range.end - range.start) as usize);
        while bytes.len() as u64 != range.end - range.start {
            let at = range.start + bytes.len() as u64;
            let first = at / GROUP * GROUP;
            let len = (range.end - first).next_multiple_of(GROUP).min(RANGE_BYTES).min(self.file.size - first);
            let proof = self.node.files.encode_range(&root, first, len).ok()??;
            let part = verified_part(&root, self.file.size, first, len, &proof).ok()?;
            let end = part.len().min((range.end - first) as usize);
            bytes.extend_from_slice(&part[(at - first) as usize..end]);
        }
        Some(bytes)
    }

    /// Wait for bytes. Without a limit for reading ahead, others have to ask for them.
    fn collect(self: &Arc<Self>, range: &Range<u64>, limit: Option<u64>) -> Result<Vec<u8>, String> {
        let mut board = self.board.lock().unwrap();
        while let Some(gap) = board.kept.gap(range) {
            if self.cancel.is_cancelled() {
                return Err(DOWNLOAD_CANCELLED.into());
            }
            let wait = if limit.is_some() { self.ask(&mut board, &gap)? } else { Duration::from_secs(1) };
            board = self.changed.wait_timeout(board, wait).unwrap().0;
        }
        if let Some(limit) = limit {
            self.look_ahead(&mut board, range, limit);
        }
        board.kept.read(range)
    }

    /// See to it that a missing part comes. Returns when to look again if nothing changes until then.
    fn ask(self: &Arc<Self>, board: &mut Board, gap: &Range<u64>) -> Result<Duration, String> {
        let unit = self.unit(board, gap)?;
        // A preview opened before Download may already be waiting on
        // discovery. Replace that request when a local download takes over.
        if let Some(i) = board.flight(&unit) {
            if !board.flights[i].downloading && self.active().is_some() {
                for pending in board.flights.swap_remove(i).tries {
                    pending.cancel.cancel();
                }
                self.launch(board, unit);
                return Ok(LEAST_LAG);
            }
            // Each try gives the next one longer, so that not all peers send the same.
            let flight = &board.flights[i];
            let lag = board.lag(&flight.part) * flight.tries.len() as u32;
            let left = lag.saturating_sub(flight.since.elapsed());
            if !left.is_zero() {
                return Ok(left);
            }
            let flight = &mut board.flights[i];
            let asked = flight.tries.last().map_or(&[][..], Try::asked);
            flight.asked.extend(asked);
            if asked.is_empty() || self.node.addresses().iter().all(|p| flight.asked.contains(p)) {
                return Ok(LEAST_LAG);
            }
            let part = flight.part.clone();
            self.launch(board, part);
            return Ok(LEAST_LAG);
        }
        if let Some(failure) = board.failed.get(&unit.start) {
            let left = failure.until.saturating_duration_since(Instant::now());
            if failure.times <= PAUSES.len() && !left.is_zero() {
                return Ok(left);
            }
            if !left.is_zero() {
                return Err(failure.error.clone());
            }
            if failure.times > PAUSES.len() {
                board.failed.remove(&unit.start);
            }
        }
        if board.flights.len() < LANES {
            let lag = board.lag(&unit);
            self.launch(board, unit);
            return Ok(lag);
        }
        Ok(Duration::from_secs(1))
    }

    /// The part to ask for: enough for the gap, along borders that peers can prove.
    fn unit(&self, board: &Board, gap: &Range<u64>) -> Result<Range<u64>, String> {
        let size = self.file.size;
        if let Some(active) = self.active() {
            // Keep header and seek requests small, even for 64 MiB torrent pieces.
            return active.range(gap.start, size, PART);
        }
        if self.root.get().is_some() && !board.by_piece {
            let start = gap.start / PART * PART;
            let range = (start / RANGE_BYTES + 1) * RANGE_BYTES;
            return Ok(start..size.min(range).min(gap.end.next_multiple_of(PART)));
        }
        let torrent = self.torrent.lock().unwrap();
        let Some(download) = &*torrent else { return Ok(gap.start..gap.start + 1) };
        let span = download.layout.interval(self.torrent().ok_or("No file source")?.file()?, size)?;
        let unit = download.layout.unit;
        let start = (span.start + gap.start) / unit * unit;
        Ok(start.saturating_sub(span.start)..(start + unit).min(span.end) - span.start)
    }

    /// Fetch a part while others go on.
    fn launch(self: &Arc<Self>, board: &mut Board, part: Range<u64>) {
        let mut lane = board.idle.pop().unwrap_or_else(|| {
            let fetcher = Fetcher::new(self.node.files.clone(), vec![]);
            match self.version {
                Some(version) => fetcher.routed(version),
                None => fetcher,
            }
        });
        let id = self.enter(board, &mut lane, part.clone());
        let shared = self.clone();
        #[cfg(test)]
        let peer = crate::torrent::swarm::TEST_PEER.get();
        std::thread::spawn(move || {
            #[cfg(test)]
            crate::torrent::swarm::TEST_PEER.set(peer);
            shared.work(lane, id, part)
        });
    }

    /// Note a request on the board, and whom it asks: not those that were asked for this part.
    fn enter(&self, board: &mut Board, lane: &mut Fetcher, part: Range<u64>) -> u64 {
        let i = board.flights.iter().position(|f| f.part == part).unwrap_or_else(|| {
            board.flights.push(Flight {
                downloading: self.active().is_some(),
                part,
                since: Instant::now(),
                tries: vec![],
                asked: HashSet::new(),
            });
            board.flights.len() - 1
        });
        let flight = &mut board.flights[i];
        let mut peers = self.node.addresses();
        peers.retain(|p| !flight.asked.contains(p));
        let behind = board.peers.behind.union(&flight.asked).copied().collect();
        lane.replace_sources(&peers, 0, board.peers.source, &behind);
        lane.defer(&behind);
        lane.last_source = None;
        *lane.asking.lock().unwrap() = None;
        let cancel = self.cancel.child_token();
        lane.cancel_with(&cancel);
        board.requests += 1;
        flight.since = Instant::now();
        let peers = lane.sources().to_vec();
        flight.tries.push(Try { id: board.requests, cancel, peers, asking: lane.asking.clone() });
        board.requests
    }

    fn work(self: Arc<Self>, mut lane: Fetcher, mut id: u64, mut part: Range<u64>) {
        loop {
            let begun = Instant::now();
            let active = self.active();
            // The download may have finished since this preview was opened.
            if self.root.get().is_none() && active.is_none() {
                if let Some(hash) = self.node.torrent_copy(&self.file) {
                    let _ = self.root.set(hash);
                }
            }
            let by_piece = self.root.get().is_none() || self.board.lock().unwrap().by_piece;
            let result = if let Some(active) = active {
                let cancel = self
                    .board
                    .lock()
                    .unwrap()
                    .flights
                    .iter()
                    .flat_map(|flight| &flight.tries)
                    .find(|t| t.id == id)
                    .map(|t| t.cancel.clone());
                let Some(cancel) = cancel else { return };
                active.read(&part, self.file.size, &cancel).map(|data| (part.start, data))
            } else if let Some(bytes) = self.stored(&part) {
                Ok((part.start, bytes))
            } else {
                match by_piece {
                    true => self.piece(&mut lane, part.start),
                    false => self.native(&mut lane, &part),
                }
            };
            let mut board = self.board.lock().unwrap();
            let done = self.land(&mut board, id, &lane, by_piece, result, begun.elapsed());
            self.changed.notify_all();
            // The connection of a request that was called off still waits for its answer.
            if !done {
                return;
            }
            let Some(next) = self.next_ahead(&board) else { return board.idle.push(lane) };
            id = self.enter(&mut board, &mut lane, next.clone());
            part = next;
        }
    }

    /// Take the result of a request. False if another one was faster.
    fn land(
        &self,
        board: &mut Board,
        id: u64,
        lane: &Fetcher,
        by_piece: bool,
        result: Result<(u64, Vec<u8>), String>,
        took: Duration,
    ) -> bool {
        let Some(i) = board.flights.iter().position(|f| f.tries.iter().any(|t| t.id == id)) else { return false };
        if self.cancel.is_cancelled() {
            board.flights.swap_remove(i);
            return false;
        }
        board.peers.behind.extend(&lane.failed);
        let mut result = result;
        if result.is_err() {
            let flight = &mut board.flights[i];
            let at = flight.tries.iter().position(|t| t.id == id).unwrap();
            flight.asked.extend(flight.tries.remove(at).peers);
            if !flight.tries.is_empty() {
                return true;
            }
            // Try the other way next time. The parts of a torrent have other borders, so nothing arrived yet.
            let switch = !by_piece && self.torrent().is_some();
            board.by_piece = switch || self.root.get().is_none();
            if switch {
                result = Ok((0, vec![]));
            }
        }
        let Flight { part, tries, .. } = board.flights.swap_remove(i);
        let result = result.and_then(|(start, bytes)| {
            for other in tries.iter().filter(|t| t.id != id) {
                other.cancel.cancel();
                if other.id < id {
                    board.peers.behind.extend(*other.asking.lock().unwrap());
                }
            }
            if let Some(source) = lane.last_source {
                let peers = &mut board.peers;
                peers.source = Some(source);
                peers.behind.remove(&source);
                let took = took / parts(&part);
                peers.pace = Some(peers.pace.map_or(took, |pace| (pace * 3 + took) / 4));
                *self.node.seen.lock().unwrap() = peers.clone();
            }
            board.kept.add(self.node.directory(), start, &bytes)
        });
        match result {
            Ok(()) => {
                board.failed.remove(&part.start);
            }
            Err(error) => {
                let times = board.failed.get(&part.start).map_or(0, |f| f.times) + 1;
                let until = Instant::now() + PAUSES.get(times - 1).copied().unwrap_or(REST);
                board.failed.insert(part.start, Failure { times, until, error });
            }
        }
        true
    }

    fn native(&self, lane: &mut Fetcher, part: &Range<u64>) -> Result<(u64, Vec<u8>), String> {
        let root = self.root.get().copied().ok_or("Invalid file root")?;
        lane.part(&root, self.file.size, part.start, part.end - part.start).map_err(|_| GONE.into())
    }

    /// Fetch the piece of a torrent at this place in the file.
    fn piece(&self, lane: &mut Fetcher, start: u64) -> Result<(u64, Vec<u8>), String> {
        let source = self.torrent().ok_or("No file source")?;
        let (span, block, at, ordinal, swarm) = {
            let mut torrent = self.torrent.lock().unwrap();
            let new = torrent.is_none();
            let download = Download::get(&mut torrent, &self.node, &source, &self.cancel)?;
            if new {
                // The borders of its pieces are known now.
                return Ok((0, vec![]));
            }
            let layout = &download.layout;
            let span = layout.interval(source.file()?, self.file.size)?;
            let ordinal = (span.start + start) / layout.unit;
            (span, layout.block(ordinal), ordinal * layout.unit, ordinal, layout.swarm(&source))
        };
        // A stopped swarm has no trusted live bitmap. Only serve complete
        // pieces from a partial after rechecking the torrent digest. A piece
        // crossing a file boundary needs the other file as well.
        if at >= span.start && at + block.size <= span.end {
            let offset = at - span.start;
            if let Some(path) = self.node.partial_file(&source) {
                if let Ok(file) = std::fs::File::open(path) {
                    let mut bytes = vec![0; block.size as usize];
                    if positioned_io::ReadAt::read_exact_at(&file, offset, &mut bytes).is_ok() && block.verifies(&bytes)
                    {
                        return Ok((offset, bytes));
                    }
                }
            }
        }
        // Only the peers of its own trackers may know of a private torrent.
        let nova = if swarm.private { Err(GONE.into()) } else { lane.verified_block(&block) };
        let bytes = match nova {
            Ok(bytes) => bytes,
            Err(_) if !extensions::is_enabled(self.node.directory(), BITTORRENT) => {
                return Err("No peer has this part. The BitTorrent bridge can look for it.".into());
            }
            Err(_) => {
                let mut client = self.swarm.lock().unwrap();
                if client.as_ref().is_none_or(|c| c.exhausted()) {
                    let trackers = ledger::with_trackers(self.node.directory(), &source).trackers;
                    let swarm = Swarm { trackers, ..swarm };
                    *client = Some(Client::cancellable(self.node.directory(), swarm, self.cancel.clone(), vec![])?);
                }
                client.as_mut().unwrap().fetch(ordinal, &block)?
            }
        };
        // A piece can hold the end of one file and the start of the next.
        let from = span.start.saturating_sub(at) as usize;
        let to = (span.end - at).min(block.size) as usize;
        Ok(((at + from as u64) - span.start, bytes[from..to].to_vec()))
    }

    /// After reads that follow each other, as in a video, keep some more ready.
    fn look_ahead(self: &Arc<Self>, board: &mut Board, read: &Range<u64>, limit: u64) {
        let before = board.runs.iter().position(|(end, _)| (read.start..read.end).contains(end));
        let before = before.map(|i| board.runs.remove(i));
        let run = before.map_or(read.end - read.start, |(end, run)| run + read.end - end);
        board.runs.push((read.end, run));
        if board.runs.len() > 4 {
            board.runs.remove(0);
        }
        if before.is_none() {
            return;
        }
        board.ahead = read.end..self.file.size.min(read.end + AHEAD.min(2 * run)).min(limit);
        while let Some(part) = self.next_ahead(board) {
            self.launch(board, part);
        }
    }

    /// The first part to keep ready that nobody is bringing. One lane stays free for what is asked for next.
    fn next_ahead(&self, board: &Board) -> Option<Range<u64>> {
        let mut start = board.ahead.start;
        while board.flights.len() < LANES - 1 && start < board.ahead.end {
            let unit = self.unit(board, &board.kept.gap(&(start..board.ahead.end))?).ok()?;
            if board.failed.contains_key(&unit.start) {
                return None;
            }
            if board.flight(&unit).is_none() {
                return Some(unit);
            }
            start = unit.end;
        }
        None
    }
}

#[cfg(test)]
mod tests;
