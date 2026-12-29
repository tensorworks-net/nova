pub(crate) use super::swarm::Client;
use super::MAX_INFO_SIZE;
use crate::{
    bencode::{self, PieceHashes},
    bridges::Hint,
    entry::TorrentSource,
    files::{hash_bytes, FileStore, Hash, RANGE_BYTES},
    merkle,
    protocol::{self, err, hash, Block, Item, MAX_BLOCK},
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::ops::Range;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Swarm {
    pub infohash: ByteBuf,
    pub trackers: Vec<String>,
    pub private: bool,
    pub unit: u64,
    pub total: u64,
}

pub(crate) struct Layout {
    pub name: String,
    pub unit: u64,
    pub hashes: PieceHashes,
    /// Where each file starts and ends, and whether it is padding.
    pub offsets: Vec<(u64, u64, bool)>,
    pub total: u64,
    pub private: bool,
    managed: bool,
}

impl Layout {
    pub fn parse(info: &[u8], t: &TorrentSource) -> Result<Self, String> {
        if info.len() as u64 != t.info_size || t.info_size > MAX_INFO_SIZE || hash_bytes(info) != hash(&t.info_root)? {
            return Err("Invalid torrent dictionary".into());
        }
        let parsed = if t.infohash.len() == 32 {
            let parsed = bencode::parse_torrent(info)?;
            if parsed.info != info || !matches!(parsed.pieces, PieceHashes::Merkle(_)) {
                return Err("Invalid v2 verification object".into());
            }
            parsed
        } else {
            bencode::parse_info(info)?
        };
        if parsed.infohash != t.infohash.as_slice() {
            return Err("Torrent dictionary does not match the signed infohash".into());
        }
        if parsed.piece_length > MAX_BLOCK {
            return Err("Unsupported piece size".into());
        }
        let v2 = matches!(parsed.pieces, PieceHashes::Merkle(_));
        let mut total = 0u64;
        let offsets = parsed
            .files
            .iter()
            .map(|file| {
                // V2 alignment gaps contribute no bytes to piece hashes.
                if v2 && file.length != 0 {
                    total = total.div_ceil(parsed.piece_length) * parsed.piece_length;
                }
                let start = total;
                total += file.length;
                (start, total, file.padding)
            })
            .collect();
        let managed = !v2 && (!cfg!(windows) || parsed.files.iter().all(|f| windows_path(&f.path)));
        Ok(Self {
            name: parsed.name,
            unit: parsed.piece_length,
            hashes: parsed.pieces,
            offsets,
            total,
            private: parsed.private,
            managed,
        })
    }
    pub fn interval(&self, file: u64, size: u64) -> Result<Range<u64>, String> {
        let &(start, end, padding) =
            self.offsets.get(usize::try_from(file).map_err(err)?).ok_or("No such torrent file")?;
        if padding || end - start != size {
            return Err("Torrent file does not match the signed entry".into());
        }
        Ok(start..end)
    }
    // A boundary piece needs every contributing file.
    pub fn remember(&self, base: &std::path::Path, files: impl IntoIterator<Item = (Hash, Range<u64>)>) {
        let parts = files.into_iter().flat_map(|(root, span)| {
            let last = self.indices(&span).last();
            let padding = last.into_iter().flat_map(move |i| {
                let end = (i * self.unit).saturating_add(self.block(i).size);
                let next = self.offsets.partition_point(|&(start, stop, _)| start < span.end || stop <= span.end);
                self.offsets[next..]
                    .iter()
                    .take_while(move |&&(start, _, padding)| padding && start < end)
                    .flat_map(move |&(start, stop, _)| self.parts(crate::pins::ZEROS, start..stop.min(end)))
            });
            self.parts(root, span.clone()).chain(padding)
        });
        if let Err(e) = crate::pins::record(base, parts) {
            eprintln!("Could not index pinned blocks: {e}");
        }
    }
    fn parts(&self, root: Hash, span: Range<u64>) -> impl Iterator<Item = crate::pins::Part> + '_ {
        self.indices(&span).map(move |i| {
            let block = self.block(i);
            let first = i * self.unit;
            let from = span.start.max(first);
            let to = span.end.min(first + block.size);
            crate::pins::Part { root, block, offset: from - first, start: from - span.start, len: to - from }
        })
    }
    /// Check stored files against every piece of the torrent.
    pub fn verify(&self, store: &FileStore, files: &[(u64, Hash, u64)]) -> Result<bool, String> {
        use std::io::Read;
        let known: std::collections::HashMap<_, _> =
            files.iter().map(|&(file, root, size)| (file, (root, size))).collect();
        let v2 = matches!(self.hashes, PieceHashes::Merkle(_));
        let mut piece = Vec::new();
        let mut index = 0;
        for (i, &(start, end, padding)) in self.offsets.iter().enumerate() {
            let size = end - start;
            let mut input: Box<dyn Read> = match known.get(&(i as u64)) {
                Some((root, len)) if !padding && *len == size => {
                    Box::new(std::io::BufReader::new(std::fs::File::open(store.path(root)).map_err(err)?))
                }
                None if padding => Box::new(std::io::repeat(0)),
                _ => return Ok(false),
            };
            let mut left = size;
            while left > 0 {
                let want = left.min(self.unit - piece.len() as u64);
                if input.by_ref().take(want).read_to_end(&mut piece).map_err(err)? as u64 != want {
                    return Ok(false);
                }
                left -= want;
                if piece.len() as u64 == self.unit || (left == 0 && (v2 || end == self.total)) {
                    if !self.block(index).verifies(&piece) {
                        return Ok(false);
                    }
                    piece.clear();
                    index += 1;
                }
            }
        }
        Ok(true)
    }
    pub fn indices(&self, span: &Range<u64>) -> Range<u64> {
        let start = span.start / self.unit;
        start..if span.is_empty() { start } else { span.end.div_ceil(self.unit) }
    }
    pub fn block(&self, i: u64) -> Block {
        match &self.hashes {
            PieceHashes::Sha1(hashes) => {
                let pos = i as usize * 20;
                Block {
                    algorithm: "sha1".into(),
                    digest: ByteBuf::from(hashes[pos..pos + 20].to_vec()),
                    size: (self.total - i * self.unit).min(self.unit),
                }
            }
            PieceHashes::Merkle(pieces) => {
                let piece = &pieces[i as usize];
                let mut digest = Vec::with_capacity(33);
                digest.push(piece.height);
                digest.extend_from_slice(&piece.root);
                Block { algorithm: merkle::ALGORITHM.into(), digest: digest.into(), size: piece.size.into() }
            }
        }
    }
    pub fn swarm(&self, t: &TorrentSource) -> Swarm {
        Swarm {
            infohash: t.infohash.clone(),
            trackers: t.trackers.clone(),
            private: self.private,
            unit: self.unit,
            total: self.total,
        }
    }
}

// A Windows drive prefix can override the destination directory.
pub(super) fn windows_path(path: &str) -> bool {
    path.split('/').all(|part| !part.contains(':') && !crate::transfers::is_device(part))
}

#[test]
fn drive_and_device_names_stay_out_of_the_managed_client() {
    assert!(windows_path("folder/file.txt"));
    for path in ["C:evil.dll", "a/D:", "a/file:stream", "NUL", "a/com1.txt"] {
        assert!(!windows_path(path), "{path}");
    }
}

pub(crate) struct Publication {
    source: TorrentSource,
    layout: Layout,
    hint: ByteBuf,
    hint_size: u64,
}
pub(crate) fn publish(
    cache: &mut Option<Publication>,
    store: &FileStore,
    t: &TorrentSource,
    file: u64,
    size: u64,
    mut emit: impl FnMut(Item) -> Result<(), String>,
) -> Result<bool, String> {
    if cache.as_ref().is_none_or(|p| p.source.info_root != t.info_root || p.source.trackers != t.trackers) {
        let root = hash(&t.info_root)?;
        if t.info_size > MAX_INFO_SIZE || store.size(&root).map_err(err)? != Some(t.info_size) {
            return Err("Missing or oversized torrent dictionary".into());
        }
        let info = store.get(&root).map_err(err)?.ok_or("Missing torrent dictionary")?;
        let layout = Layout::parse(&info, t)?;
        if layout.private {
            return Err(format!(
                "“{}” is a private torrent, which may only be shared through its own tracker. Remove it from this index to publish.",
                layout.name
            ));
        }
        let hint = protocol::encode(&Hint::Torrent(layout.swarm(t)))?;
        let hint_size = hint.len() as u64;
        let hint = protocol::put(store, &hint)?;
        emit(Item::Range { root: hint.clone(), size: hint_size, start: 0 })?;
        for start in (0..t.info_size).step_by(RANGE_BYTES as usize) {
            emit(Item::Range { root: t.info_root.clone(), size: t.info_size, start })?;
        }
        *cache = Some(Publication { source: t.clone(), layout, hint, hint_size });
    }
    let p = cache.as_ref().unwrap();
    if p.source.infohash != t.infohash || p.source.info_size != t.info_size {
        return Err("Conflicting torrent source".into());
    }
    let span = p.layout.interval(file, size)?;
    for ordinal in p.layout.indices(&span) {
        emit(Item::Block { block: p.layout.block(ordinal), hint: p.hint.clone(), hint_size: p.hint_size, ordinal })?;
    }
    Ok(true)
}

pub(crate) struct Download {
    source: TorrentSource,
    /// The source with the trackers that only this device knows.
    pub full: TorrentSource,
    pub layout: Layout,
    pub info: Vec<u8>,
    client: Option<Client>,
    // Adjacent files in a v1 torrent often share a verified boundary piece.
    boundary: Option<(u64, Vec<u8>)>,
    pub(crate) permit: Option<super::queue::Permit>,
    /// The torrent in the BitTorrent client, once a file has to come from there.
    pub managed: Option<super::Managed>,
}

impl Download {
    pub fn get<'a>(
        batch: &'a mut Option<Self>,
        node: &crate::Nova,
        t: &TorrentSource,
        cancel: &crate::DownloadCancel,
    ) -> Result<&'a mut Self, String> {
        if batch.as_ref().is_none_or(|b| {
            b.source.info_root != t.info_root
                || b.source.infohash != t.infohash
                || b.source.info_size != t.info_size
                || b.source.trackers != t.trackers
        }) {
            let (layout, info) = super::fetch_layout(&mut node.fetcher().cancellable(cancel), &node.files, t)?;
            let info = if matches!(layout.hashes, PieceHashes::Sha1(_)) { info } else { Vec::new() };
            let mut full = super::ledger::with_trackers(node.directory(), t);
            full.trackers = super::activity::settings(node.directory())?.trackers_for(full.trackers, layout.private);
            *batch = Some(Self {
                source: t.clone(),
                full,
                layout,
                info,
                boundary: None,
                client: None,
                permit: None,
                managed: None,
            });
        }
        Ok(batch.as_mut().unwrap())
    }

    /// Whether the client has a part of this file.
    pub fn has_begun(&self, file: &crate::FileEntry) -> bool {
        let source = file.source.as_ref().and_then(|s| crate::entry::Source::from_json(s).ok());
        let t = source.as_ref().and_then(crate::entry::Source::torrent);
        t.filter(|t| t.infohash == self.source.infohash)
            .and_then(|t| self.managed.as_ref()?.has_begun(t.file?).then_some(()))
            .is_some()
    }

    /// Let go of what holds the token of an interrupted download.
    pub fn interrupt(&mut self) {
        self.client = None;
        if let Some(managed) = &self.managed {
            managed.release();
        }
    }
}

/// Pieces that are asked for ahead of the one that a file needs next.
const PLAN: usize = 512;

pub(crate) fn restore(
    node: &crate::Nova,
    download: &mut Download,
    t: &TorrentSource,
    file: &crate::FileEntry,
    party: &crate::transfers::Party<'_>,
    cancel: &crate::DownloadCancel,
    progress: &mut (dyn FnMut(&'static str, u64, Option<crate::BlockMap>) + Send),
) -> Result<Option<(Hash, std::path::PathBuf)>, String> {
    use crate::{bridges::Provider, net::Fetcher, BlockMap};
    use std::{
        fs,
        io::{Seek, SeekFrom, Write},
    };
    let Download { layout, client: swarm, managed: joined, full, permit, boundary, .. } = download;
    let (layout, joined) = (&*layout, joined.is_some());
    let number = t.file()?;
    let span = layout.interval(number, file.size)?;
    let pieces = layout.indices(&span);
    let count = pieces.end - pieces.start;
    let mut map = BlockMap::native(file.size, 0);
    map.unit = layout.unit;
    map.torrent = true;
    map.total = count;
    // Only the peers of its own trackers may know of a private torrent.
    let peers = if layout.private { vec![] } else { node.addresses() };
    // A managed session may wait indefinitely for peers. With another
    // bridge available, sample the swarm with the bounded piece client.
    let mirror = file.mirror_bridges().iter().any(|&id| {
        crate::extensions::is_enabled(node.directory(), id)
            && (id != crate::USENET || std::env::var_os("NOVA_NNTP_HOST").is_some())
    });
    let policy = super::activity::settings(node.directory())?;
    let managed = layout.managed && (joined || !mirror) && !policy.connection.restricted() && policy.pex;
    let partials = party.partials(node, t, layout, None)?;
    let path = partials.0.get(&(number as usize)).cloned().ok_or("Missing torrent partial")?;
    crate::transfers::migrate_partial(&staged(node, t, number), &path)?;
    let mut output =
        fs::File::options().create(true).truncate(false).read(true).write(true).open(&path).map_err(err)?;
    output.try_lock().map_err(|_| "Another download of this file is running")?;
    let saved = output.metadata().map_err(err)?.len().min(file.size);
    let mut sum = blake3::Hasher::new();
    let mut done = 0;
    // A fast connection can take more work while another is still waiting.
    // Bound the entire window (including out-of-order results) by bytes.
    let window = count.min((MAX_BLOCK / layout.unit).clamp(1, 8));
    let mut via = "Nova pieces";
    let complete = std::thread::scope(|scope| -> Result<bool, String> {
        let mut pending = std::collections::BTreeMap::new();
        let mut plan = pieces.clone();
        if let Some((i, bytes)) = boundary.take().filter(|(i, _)| *i == pieces.start && count > 0) {
            pending.insert(i, (false, Some(bytes)));
            plan.next();
        }
        let (submit, jobs) = std::sync::mpsc::channel::<u64>();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(jobs));
        let (send, receive) = std::sync::mpsc::channel();
        let lanes = window.min(count - pending.len() as u64).min(4);
        for lane in 0..lanes {
            let (jobs, send) = (jobs.clone(), send.clone());
            let mut order = peers.clone();
            let n = order.len();
            if n != 0 {
                order.rotate_left(lane as usize % n);
            }
            let mut fetch = Fetcher::new(node.files.clone(), order).cancellable(cancel);
            let first = span.start;
            scope.spawn(move || loop {
                // Release the queue lock before any network or disk I/O.
                let job = jobs.lock().unwrap().recv();
                let Ok(i) = job else { break };
                if cancel.is_cancelled() {
                    break;
                }
                let block = layout.block(i);
                let pos = i * layout.unit;
                let reuse = pos >= first && pos - first + block.size <= saved;
                let data = if reuse { None } else { fetch.verified_block(&block).ok() };
                if send.send((i, (reuse, data))).is_err() {
                    break;
                }
            });
        }
        drop(send);
        drop(jobs);
        let retry = if layout.private { Fetcher::new(node.files.clone(), vec![]) } else { node.fetcher() };
        let mut retry = retry.cancellable(cancel);
        let mut planned = false;
        for (j, i) in pieces.clone().enumerate() {
            while plan.start < plan.end && plan.start - i < window {
                submit.send(plan.next().unwrap()).map_err(err)?;
            }
            while !pending.contains_key(&i) {
                let (ordinal, result) = receive.recv().map_err(err)?;
                pending.insert(ordinal, result);
            }
            let (reuse, mut data) = pending.remove(&i).unwrap();
            crate::transfers::check_cancel(cancel)?;
            let block = layout.block(i);
            let start = i * layout.unit;
            if reuse {
                let mut bytes = vec![0; block.size as usize];
                use std::io::Read;
                output.read_exact(&mut bytes).map_err(err)?;
                output.seek(SeekFrom::Start(done)).map_err(err)?;
                data = if block.verifies(&bytes) { Some(bytes) } else { retry.verified_block(&block).ok() };
            }
            let wait = party.wait_for_peers && !mirror;
            let mut backoff = crate::queue::Patience::default();
            let bytes = loop {
                if data.is_none()
                    && permit.is_none()
                    && crate::extensions::is_enabled(node.directory(), crate::BITTORRENT)
                {
                    *permit = Some(
                        node.bridge
                            .queue
                            .enter(&t.infohash, &policy, cancel, || progress("Queued", done, Some(map.clone())))?,
                    );
                }
                match data {
                    Some(bytes) => break bytes,
                    None if !crate::extensions::is_enabled(node.directory(), crate::BITTORRENT) => {
                        if !wait {
                            return Err(format!(
                                "Missing verified piece {i}. Enable the BitTorrent bridge or retry when Nova peers return."
                            ));
                        }
                    }
                    // The client takes pieces of all files from many peers at once.
                    None if managed && (joined || done == 0 || saved == file.size) => return Ok(false),
                    None => {
                        via = "Nova + BitTorrent";
                        if swarm.as_ref().is_none_or(|client| client.is_spent()) {
                            let initial = node.bridge.candidates.lock().unwrap().take(&t.infohash, &policy);
                            let payload =
                                layout.offsets.iter().filter(|(_, _, pad)| !*pad).map(|(a, b, _)| b - a).sum();
                            *swarm = Some(Client::open(
                                node.directory(),
                                layout.swarm(full),
                                cancel.clone(),
                                initial,
                                Some(payload),
                            )?);
                        }
                        let client = swarm.as_mut().unwrap();
                        if !managed && !planned && !client.expects(i, PLAN / 4) {
                            // Also the files that follow, as small ones take longer to ask for than to get.
                            let after = party
                                .members(node, t)
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|m| m.file as u64 != number);
                            let after = after.filter_map(|m| layout.interval(m.file as u64, m.size).ok());
                            let after = after.flat_map(|span| layout.indices(&span));
                            client.expect((i..pieces.end).chain(after).take(PLAN).map(|i| (i, layout.block(i))));
                            planned = true;
                        }
                        match client.fetch(i, &block) {
                            Ok(data) => {
                                if let Some(slot) = permit.as_ref() {
                                    slot.received(data.len() as u64)
                                }
                                break data;
                            }
                            Err(_) if managed => return Ok(false),
                            Err(e) if wait && e == super::swarm::UNAVAILABLE => (),
                            Err(e) => return Err(e),
                        }
                    }
                };
                let mut missing = map.clone();
                missing.mark_unavailable(j as u64);
                progress(crate::WAITING, done, Some(missing));
                backoff.wait(|| false, cancel);
                crate::transfers::check_cancel(cancel)?;
                let fresh = if layout.private { Fetcher::new(node.files.clone(), vec![]) } else { node.fetcher() };
                data = fresh.cancellable(cancel).verified_block(&block).ok();
            };
            let from = span.start.saturating_sub(start) as usize;
            let to = (span.end - start).min(block.size) as usize;
            let part = &bytes[from..to];
            output.write_all(part).map_err(err)?;
            sum.update(part);
            done += part.len() as u64;
            if (from != 0 || to < bytes.len()) && i + 1 == pieces.end {
                *boundary = Some((i, bytes));
            }
            map.saved = j as u64 + 1;
            progress(via, done, Some(map.clone()));
        }
        Ok(true)
    })?;
    crate::transfers::check_cancel(cancel)?;
    if !complete {
        drop(output);
        return Ok(None);
    }
    let root = *sum.finalize().as_bytes();
    if done != file.size || file.root.as_ref().is_some_and(|r| crate::files::parse_hash(r) != Some(root)) {
        return Err("Reconstructed bytes differ from the signed file".into());
    }
    output.set_len(done).map_err(err)?;
    output.sync_all().map_err(err)?;
    drop(output);
    if node.partial_file(t).as_ref() != Some(&path) {
        return Err("The torrent partial was replaced. Nova left it untouched.".into());
    }
    node.files.verify(&path, Some(&root), Some(cancel)).map_err(err)?;
    if !layout.private {
        layout.remember(node.directory(), [(root, span)]);
    }
    Ok(Some((root, path)))
}

/// Where the pieces of a file are put together that do not come from the client.
pub(crate) fn staged(node: &crate::Nova, t: &TorrentSource, file: u64) -> std::path::PathBuf {
    node.directory().join("files").join(format!("{}-{file}.pieces", hex::encode(&t.info_root)))
}
