use crate::{
    files::{parse_hash, FileStore, Hash},
    index,
    net::{Endpoint, Fetcher},
    protocol::{self, decode, encode, err, hash, Config, Item, Link, Node},
    query::{Query, SearchEngine},
    FileEntry,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::collections::BTreeSet;
mod indexed;
mod routes;
use crate::query::{Op, Scalar};
pub(crate) use routes::Routes;

const PROBES: usize = 8;

#[derive(Serialize, Deserialize)]
enum Request {
    Head,
    Population { epoch: u64 },
    Top { query: Query, limit: u16 },
    Group(indexed::Group),
    Preserve { nonce: ByteBuf, group: ByteBuf },
    Assign { holder: ByteBuf, content: bool, depth: u8 },
    Survey { nonce: ByteBuf, prefix: String, content: bool, holder: ByteBuf },
    Receipt { prefix: String, content: bool, holder: ByteBuf, positions: ByteBuf },
    Have { nonce: ByteBuf, prefix: String, content: bool },
    Search { prefix: String, positions: ByteBuf, query: Query, limit: u16 },
}
#[derive(Serialize, Deserialize)]
struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<ByteBuf>,
    proof: ByteBuf,
    positions: ByteBuf,
}

fn topic(alias: &Hash) -> Hash {
    blake3::derive_key(protocol::PARTITIONS, alias)
}
fn proof(version: &Hash, request: &[u8]) -> ByteBuf {
    ByteBuf::from(blake3::keyed_hash(version, request).as_bytes().to_vec())
}

pub(crate) fn locate(fetch: &mut Fetcher, mut link: Link, prefix: &str, content: bool) -> Result<Vec<Item>, String> {
    if !protocol::valid_prefix(prefix) {
        return Err("Invalid prefix".into());
    }
    for i in 0..=prefix.len() {
        let bytes = fetch.block(&link.hash()?)?;
        match protocol::node(&bytes, &link, &prefix[..i], content)? {
            Node::Leaf(items) => return Ok(items),
            Node::Branch(children) => {
                let digit = prefix.as_bytes().get(i).and_then(|c| (*c as char).to_digit(16)).ok_or("Not a leaf")? as u8;
                link = children.into_iter().find(|c| c.digit == digit).ok_or("No such partition")?.link;
            }
        }
    }
    Err("Invalid partition".into())
}
/// Say that these records will be read next.
fn expect<'a>(fetch: &mut Fetcher, items: impl Iterator<Item = &'a Item>) {
    let items: Vec<_> = items.cloned().collect();
    crate::files::RangeSource::expect(fetch, protocol::manifests(&items).unwrap_or_default());
}
pub(crate) fn read(fetch: &mut Fetcher, item: &Item, config: &Config) -> Result<FileEntry, String> {
    let Item::File { manifest, .. } = item else { return Err("Expected a metadata record".into()) };
    item.read(&fetch.block(&hash(manifest)?)?, config)
}

#[derive(Serialize, Deserialize)]
struct Head {
    seq: u64,
    sealed: String,
}
pub(crate) fn remote_head(fetch: &mut Fetcher, peer: Endpoint, token: &Hash) -> Option<(u64, String)> {
    let bytes = fetch.rpc(peer, token, &encode(&Request::Head).ok()?).ok()?;
    let Head { seq, sealed } = decode(&bytes).ok()?;
    (seq <= index::MAX_CHAIN_LEN && parse_hash(&sealed).is_some()).then_some((seq, sealed))
}

type VerifiedHead = (Hash, index::Manifest, index::ChainInfo, Fetcher);

impl crate::Nova {
    pub fn follow_for_replication(&self, id: &str, trust: Option<&str>) -> Result<crate::FetchOutcome, String> {
        self.fetch_light(id, trust)
    }

    /// Head announcements are hints. Only a fully verified descendant of the
    /// supplied manifest can replace it before loading the directory.
    pub(crate) fn newer_head(
        &self,
        base: Hash,
        chain: &index::ChainInfo,
        source: Option<Endpoint>,
    ) -> Result<Option<VerifiedHead>, String> {
        let root = parse_hash(&chain.index_id).ok_or("Bad index ID")?;
        let alias = hex::encode(self.files.alias(&root));
        let token = parse_hash(&crate::sync::topic(&alias)).ok_or("Bad topic")?;
        let mut peers = self.addresses();
        if let Some(peer) = source.filter(|p| !peers.contains(p)) {
            peers.push(peer);
        }
        let mut candidates = std::collections::BTreeMap::<(u64, Hash), Vec<Endpoint>>::new();
        // Query in bounded batches so one unresponsive peer doesn't delay every other reply.
        for batch in peers.chunks(PROBES) {
            std::thread::scope(|scope| {
                let queries: Vec<_> = batch
                    .iter()
                    .map(|&peer| {
                        let mut client = Fetcher::new(self.files.clone(), vec![peer]);
                        (peer, scope.spawn(move || remote_head(&mut client, peer, &token)))
                    })
                    .collect();
                for (peer, query) in queries {
                    let Some((seq, sealed)) = query.join().ok().flatten() else { continue };
                    if seq < chain.seq {
                        continue;
                    }
                    let Some(hash) = parse_hash(&crate::sync::seal_head(&alias, seq, &sealed)) else { continue };
                    if hash != base {
                        candidates.entry((seq, hash)).or_default().push(peer);
                    }
                }
            });
        }
        let mut selected = None;
        let mut ancestry = BTreeSet::new();
        for ((seq, head), sources) in candidates.into_iter().rev() {
            if ancestry.contains(&head) {
                continue;
            }
            // Ask the advertising peers for the manifest before routing any
            // other requests by that hash.
            let mut probe = Fetcher::new(self.files.clone(), sources.clone());
            let Ok(bytes) = probe.block(&head) else { continue };
            let Ok(manifest) = index::Manifest::decode(&bytes) else { continue };
            if manifest.seq != seq || manifest.index_id_or(&head) != Ok(root) || manifest.signer_hex() != chain.signer {
                continue;
            }
            let mut from = sources;
            for &peer in &peers {
                if !from.contains(&peer) {
                    from.push(peer);
                }
            }
            let mut fetcher = Fetcher::new(self.files.clone(), from).routed(head);
            let mut parents = BTreeSet::new();
            let verified = index::verify_chain(&manifest, &head, &mut |hash| {
                parents.insert(*hash);
                self.files.fetch_small(&mut fetcher, hash).map_err(|e| e.to_string())
            });
            if let Ok(verified) = verified {
                // The highest valid candidate comes first. Another valid head
                // outside its ancestry is a fork, even at the same sequence.
                if !parents.contains(&base) || selected.is_some() {
                    return Err(
                        "Conflicting signed versions. Coordinate with the other publishers before continuing.".into()
                    );
                }
                self.files.import_bytes(&bytes).map_err(err)?;
                ancestry = parents;
                selected = Some((head, manifest, verified, fetcher));
            }
        }
        Ok(selected)
    }
}

pub(crate) fn population(files: &FileStore, peer: Endpoint, epoch: u64, digest: &Hash) -> Result<Vec<u8>, String> {
    Fetcher::new(files.clone(), vec![]).rpc(peer, digest, &encode(&Request::Population { epoch })?)
}

pub(crate) fn respond(files: &FileStore, token: &Hash, data: &[u8]) -> Result<Vec<u8>, String> {
    let request: Request = decode(data)?;
    if let Request::Population { epoch } = request {
        return files
            .routes
            .discovery
            .get()
            .and_then(|d| d.upgrade())
            .and_then(|d| d.population.summary(epoch, token))
            .ok_or_else(|| "Population estimate unavailable".into());
    }
    let heads = files.heads.refresh(files.base());
    if matches!(request, Request::Head) {
        let (alias, seq, version) = heads.head(token).ok_or("Unknown dataset")?;
        return encode(&Head { seq, sealed: crate::sync::seal_head(&alias, seq, &version) });
    }
    let entry = heads.versions.get(token).ok_or("Unknown topic")?;
    let (version, publisher) = (entry.hash, entry.publisher);
    let (directory, config) = protocol::catalog(files, &hex::encode(version))?;
    // Encrypted indexes require local query evaluation.
    if config.reader.encrypted() && matches!(request, Request::Top { .. } | Request::Group(_) | Request::Search { .. })
    {
        return Err("Encrypted indexes are searched locally".into());
    }
    let mut local = Fetcher::new(files.clone(), vec![]);
    let identity =
        |b: &ByteBuf| -> Result<[u8; 16], String> { b.as_ref().try_into().map_err(|_| "Bad receipt ID".into()) };
    let mut detail = None;
    let survey = match &request {
        Request::Survey { holder, .. } if publisher => Some(identity(holder)?),
        _ => None,
    };
    let positions = match request {
        Request::Head | Request::Population { .. } => unreachable!(),
        Request::Preserve { nonce, group } => {
            if nonce.len() != 16 || group.len() != 32 {
                return Err("Bad preservation probe".into());
            }
            detail = Some(crate::replication::membership(files.base(), &entry.dataset, &version, &group)?.into());
            vec![]
        }
        Request::Top { query, limit } => {
            detail = Some(indexed::serve(files, token, &directory, &config, query, limit)?);
            vec![]
        }
        Request::Group(group) => {
            let (covered, ids) = indexed::group(files, &directory.metadata, &config, &entry.dataset, group)?;
            detail = Some(ids);
            covered
        }
        Request::Assign { holder, content, depth } if publisher => {
            detail = files
                .routes
                .placement
                .lock()
                .unwrap()
                .assign((version, content, depth), identity(&holder)?)
                .map(ByteBuf::from);
            vec![]
        }
        Request::Receipt { prefix, content, holder, positions } if publisher => {
            let root = if content { directory.content } else { directory.metadata };
            let items = locate(&mut local, root.clone(), &prefix, content)?;
            validate_positions(&positions, items.len())?;
            // Only canonical leaf prefixes may identify receipts.
            if !prefix.is_empty() && locate(&mut local, root, &prefix[..prefix.len() - 1], content).is_ok() {
                return Err("Receipt is not for a whole leaf".into());
            }
            files.routes.placement.lock().unwrap().record((version, content, prefix), identity(&holder)?, &positions);
            vec![]
        }
        Request::Assign { .. } | Request::Receipt { .. } => return Err("No placement service".into()),
        Request::Survey { nonce, prefix, content, .. } | Request::Have { nonce, prefix, content } => {
            if nonce.len() != 16 {
                return Err("Bad challenge".into());
            }
            let items =
                locate(&mut local, if content { directory.content } else { directory.metadata }, &prefix, content)?;
            if let Some(who) = survey {
                let counts =
                    files.routes.placement.lock().unwrap().counts((version, content, prefix), who, items.len());
                detail = Some(ByteBuf::from(counts));
            }
            let mut present = vec![];
            let pools = crate::replication::object_dirs(files.base());
            for (i, item) in items.iter().enumerate() {
                let owns = match item {
                    Item::File { manifest, .. } => files.has(&hash(manifest)?),
                    Item::Range { root, size, .. } => files.size(&hash(root)?).map_err(err)? == Some(*size),
                    Item::Block { block, .. } => crate::pins::lookup(files.base(), &block.address()?).is_some(),
                };
                let key = item.object()?;
                if owns || pools.iter().any(|p| p.join(&key).is_file()) {
                    present.push(i as u8)
                }
            }
            present
        }
        Request::Search { prefix, positions, query, limit } => {
            query.validate()?;
            let items = locate(&mut local, directory.metadata, &prefix, false)?;
            validate_positions(&positions, items.len())?;
            if limit == 0 || limit as usize > protocol::LEAF {
                return Err("Bad result limit".into());
            }
            let mut rows = vec![];
            let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
            for &i in positions.iter() {
                if std::time::Instant::now() >= until {
                    return Err("Search took too long".into());
                }
                rows.push(read(&mut local, &items[i as usize], &config)?)
            }
            let hits = rows.search(&query, &config.schema, limit as usize)?;
            let mut found = vec![];
            for &i in positions.iter() {
                if matches!(items[i as usize],Item::File{id,..} if hits.iter().any(|h|h.id==id)) {
                    found.push(i)
                }
            }
            found
        }
    };
    encode(&Answer { detail, positions: ByteBuf::from(positions), proof: proof(&version, data) })
}

fn validate_positions(pos: &[u8], count: usize) -> Result<(), String> {
    if pos.len() > count || pos.iter().any(|i| *i as usize >= count) || pos.windows(2).any(|w| w[0] >= w[1]) {
        return Err("Invalid availability or result positions".into());
    }
    Ok(())
}
fn ask(fetch: &mut Fetcher, peer: Endpoint, v: &Hash, request: Request, count: usize) -> Result<Answer, String> {
    let msg = encode(&request)?;
    let result: Answer = decode(&fetch.rpc(peer, &topic(&fetch.alias(v)), &msg)?)?;
    if result.proof != proof(v, &msg) {
        return Err("Reply is for a different version or request".into());
    }
    validate_positions(&result.positions, count)?;
    Ok(result)
}
fn send(fetch: &mut Fetcher, peer: Endpoint, v: &Hash, request: Request, count: usize) -> Result<Vec<u8>, String> {
    Ok(ask(fetch, peer, v, request, count)?.positions.into_vec())
}

pub(crate) fn membership(fetch: &mut Fetcher, peer: Endpoint, v: &Hash, group: &Hash) -> Option<Vec<u8>> {
    let req = Request::Preserve { nonce: rand::random::<[u8; 16]>().to_vec().into(), group: group.to_vec().into() };
    Some(ask(fetch, peer, v, req, 0).ok()?.detail?.into_vec())
}

pub(crate) fn group_inventory(
    fetch: &mut Fetcher,
    peers: impl Iterator<Item = Endpoint>,
    version: &Hash,
    content: bool,
    prefix: &str,
    count: usize,
) -> Inventory {
    let mut owners = vec![vec![]; count];
    for peer in peers {
        let req = Request::Have { nonce: rand::random::<[u8; 16]>().to_vec().into(), prefix: prefix.into(), content };
        if let Ok(positions) = send(fetch, peer, version, req, count) {
            for i in positions {
                owners[i as usize].push(peer);
            }
        }
    }
    Inventory { owners, copies: vec![], coordinator: None }
}

pub(crate) struct Inventory {
    pub owners: Vec<Vec<Endpoint>>,
    pub copies: Vec<u8>,
    pub coordinator: Option<Endpoint>,
}

fn holder(v: &Hash, seed: u64) -> ByteBuf {
    ByteBuf::from(blake3::keyed_hash(v, &seed.to_be_bytes()).as_bytes()[..16].to_vec())
}
pub(crate) struct Planner<'a> {
    pub files: &'a FileStore,
    pub peers: &'a [Endpoint],
    pub version: Hash,
    pub seed: u64,
    pub content: bool,
}
impl Planner<'_> {
    pub fn assignment(&self, fetch: &mut Fetcher, depth: u8) -> Option<String> {
        let v = self.version;
        for peer in self.files.routes.order(v, self.content, "", None, self.peers).into_iter().take(PROBES) {
            let req = Request::Assign { holder: holder(&v, self.seed), content: self.content, depth };
            if let Ok(Answer { detail: Some(path), .. }) = ask(fetch, peer, &v, req, 0) {
                if path.len() == depth as usize && path.iter().all(|n| *n < 16) {
                    self.files.routes.note(v, false, "", peer);
                    return Some(path.iter().map(|n| char::from_digit(*n as u32, 16).unwrap()).collect());
                }
            }
        }
        None
    }

    pub fn inventory(&self, fetch: &mut Fetcher, p: &str, count: usize) -> Inventory {
        let v = self.version;
        let content = self.content;
        let mut sampled = vec![0; count];
        let mut out = Inventory { owners: vec![vec![]; count], copies: vec![0; count], coordinator: None };
        for peer in self.files.routes.order(v, content, p, fetch.last_source, self.peers).into_iter().take(PROBES) {
            let challenge = || ByteBuf::from(rand::random::<[u8; 16]>().to_vec());
            let req = Request::Survey { nonce: challenge(), prefix: p.into(), content, holder: holder(&v, self.seed) };
            let Ok(reply) = ask(fetch, peer, &v, req, count).or_else(|_| {
                ask(fetch, peer, &v, Request::Have { nonce: challenge(), prefix: p.into(), content }, count)
            }) else {
                continue;
            };
            for i in reply.positions.iter() {
                out.owners[*i as usize].push(peer);
            }
            if let Some(copies) = reply.detail.filter(|c| c.len() == count) {
                out.coordinator = Some(peer);
                for (n, c) in out.copies.iter_mut().zip(copies.iter()) {
                    *n = (*n).max(*c);
                }
                self.files.routes.note(v, false, "", peer);
                if out.owners.iter().all(|o| !o.is_empty()) {
                    break;
                }
            } else {
                for i in reply.positions.iter() {
                    sampled[*i as usize] += 1
                }
            }
        }
        // A direct observation and a receipt may describe the same copy.
        for (n, direct) in out.copies.iter_mut().zip(sampled) {
            *n = (*n).max(direct);
        }
        out
    }

    pub fn confirm(&self, fetch: &mut Fetcher, peer: Endpoint, prefix: String, positions: Vec<u8>) {
        let req = Request::Receipt {
            prefix,
            content: self.content,
            holder: holder(&self.version, self.seed),
            positions: positions.into(),
        };
        let _ = send(fetch, peer, &self.version, req, 0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Use local data only.
    Local,
    /// Verify returned hits. Peers can omit matches.
    Distributed,
    /// Evaluate every record locally, fetching missing data from peers.
    Verify,
}

#[derive(Serialize, Debug, Default)]
pub struct Coverage {
    pub version: String,
    pub total: u64,
    pub evaluated: u64,
    pub peer_evaluated: u64,
    pub missing: u64,
    pub missing_prefixes: Vec<String>,
}
impl Coverage {
    /// What a search of this index could not promise.
    pub fn warnings(&self, name: &str) -> Vec<String> {
        let missing =
            (self.missing > 0).then(|| format!("{name} · {} of {} records unavailable", self.missing, self.total));
        let claimed = (self.peer_evaluated > 0).then(|| format!("{name} · peer hits verified, omissions possible"));
        missing.into_iter().chain(claimed).collect()
    }

    fn missing(&mut self, p: &str, n: u64) {
        self.missing += n;
        if self.missing_prefixes.len() < 32 {
            self.missing_prefixes.push(p.into())
        }
    }
}
pub(crate) struct Plan<'a> {
    pub files: &'a FileStore,
    pub peers: Vec<Endpoint>,
    pub mode: Mode,
    pub version: Hash,
    pub query: &'a Query,
    pub config: &'a Config,
    pub k: usize,
}
struct Partition {
    prefix: String,
    items: Vec<Item>,
    source: Option<Endpoint>,
}
impl Plan<'_> {
    fn leaf(&self, part: Partition, worker: &mut Fetcher) -> (String, Vec<FileEntry>, u64, u64, u64) {
        let Partition { prefix, items, source: owner } = part;
        let mut local = Fetcher::new(self.files.clone(), vec![]);
        let fetch = if self.mode == Mode::Verify { &mut *worker } else { &mut local };
        let mut hits = vec![];
        let mut pending = BTreeSet::new();
        expect(fetch, items.iter());
        for (i, item) in items.iter().enumerate() {
            match read(fetch, item, self.config) {
                Ok(row) => {
                    if self.query.matches(&row, &self.config.schema) {
                        hits.push(row)
                    }
                }
                Err(_) => {
                    pending.insert(i as u8);
                }
            }
        }
        let mut checked = items.len() - pending.len();
        let mut remote = 0;
        if self.mode == Mode::Distributed && !pending.is_empty() {
            let peers = self.files.routes.order(self.version, false, &prefix, owner, &self.peers);
            let mut probes = 0;
            let mut fallback = Vec::new();
            for &peer in &peers {
                if pending.is_empty() || probes >= PROBES {
                    break;
                }
                probes += 1;
                let request = Request::Have {
                    nonce: ByteBuf::from(rand::random::<[u8; 16]>().to_vec()),
                    prefix: prefix.clone(),
                    content: false,
                };
                let Ok(mask) = send(worker, peer, &self.version, request, items.len()) else { continue };
                let ask: Vec<u8> = mask.into_iter().filter(|i| pending.contains(i)).collect();
                if ask.is_empty() {
                    continue;
                }
                fallback.push(peer);
                worker.set_sources(vec![peer]);
                let limit = self.k.min(ask.len());
                let request = Request::Search {
                    prefix: prefix.clone(),
                    positions: ByteBuf::from(ask.clone()),
                    query: self.query.clone(),
                    limit: limit as u16,
                };
                let Ok(found) = send(worker, peer, &self.version, request, items.len()) else { continue };
                if found.len() > limit || found.iter().any(|i| !ask.contains(i)) {
                    continue;
                }
                expect(worker, found.iter().map(|i| &items[*i as usize]));
                let rows =
                    found.iter().map(|i| read(worker, &items[*i as usize], self.config)).collect::<Result<Vec<_>, _>>();
                let Ok(rows) = rows else { continue };
                if !rows.iter().all(|r| self.query.matches(r, &self.config.schema)) {
                    continue;
                }
                self.files.routes.note(self.version, false, &prefix, peer);
                // Productive probes do not count as misses.
                probes -= 1;
                hits.extend(rows);
                remote += ask.len();
                for i in ask {
                    pending.remove(&i);
                }
            }
            if !pending.is_empty() {
                for &p in peers.iter().take(2) {
                    if !fallback.contains(&p) {
                        fallback.push(p);
                    }
                }
                worker.set_sources(fallback);
            }
            expect(worker, pending.iter().map(|i| &items[*i as usize]));
            pending.retain(|&i| {
                if let Ok(row) = read(worker, &items[i as usize], self.config) {
                    checked += 1;
                    if self.query.matches(&row, &self.config.schema) {
                        hits.push(row)
                    }
                    false
                } else {
                    true
                }
            });
        }
        (prefix, hits, checked as u64, remote as u64, pending.len() as u64)
    }
    pub fn run(&self, link: Link, mut visit: impl FnMut(FileEntry)) -> Result<Coverage, String> {
        let mut status = Coverage { version: hex::encode(self.version), total: link.count, ..Default::default() };
        let mut fetch =
            Fetcher::planned(self.files.clone(), self.files.routes.order(self.version, false, "", None, &self.peers));
        if self.mode != Mode::Local {
            fetch = fetch.routed(self.version);
        }
        if link.count == 0 {
            return Ok(status);
        }
        // Signed subtree counts let exact ID queries skip unrelated branches.
        let exact = self.query.filters.iter().find_map(|f| {
            if f.field != "id" || !matches!(f.op, Op::Eq | Op::Prefix) {
                return None;
            }
            match f.value {
                Scalar::Int(i) if i > 0 => Some(i as u64),
                Scalar::Uint(i) if i > 0 => Some(i),
                _ => None,
            }
        });
        let key = exact.map(protocol::file_key);
        std::thread::scope(|scope| {
            let mut lanes = Vec::new();
            if exact.is_none() {
                for _ in 0..4 {
                    let mut worker = fetch.lane();
                    let (submit, jobs) = std::sync::mpsc::sync_channel(1);
                    let (reply, answers) = std::sync::mpsc::sync_channel(1);
                    scope.spawn(move || {
                        for job in jobs {
                            if reply.send(self.leaf(job, &mut worker)).is_err() {
                                break;
                            }
                        }
                    });
                    lanes.push((submit, answers));
                }
            }
            let mut rank_remote = exact.is_none() && self.mode == Mode::Distributed && self.k <= protocol::LEAF;
            let mut candidate = (rank_remote && link.count >= (8 * self.k).max(512) as u64).then(|| link.clone());
            let mut stack = vec![(String::new(), link)];
            let mut groups = indexed::Groups::default();
            while !stack.is_empty() {
                let mut batch = vec![];
                while batch.len() < 4 {
                    let Some((prefix, link)) = stack.pop() else { break };
                    let Ok(bytes) = fetch.block(&link.hash()?) else {
                        candidate = None;
                        status.missing(&prefix, link.count);
                        continue;
                    };
                    let node = protocol::node(&bytes, &link, &prefix, false)?;
                    if fetch.last_source.is_none() {
                        rank_remote = false;
                        candidate = None;
                    }
                    if prefix.is_empty() {
                        if let Some(source) = fetch.last_source {
                            self.files.routes.note(self.version, false, "", source);
                        }
                    }
                    match node {
                        Node::Branch(children) => {
                            for c in children.into_iter().rev() {
                                let path = format!("{prefix}{:x}", c.digit);
                                if key.as_ref().is_some_and(|k| !k.starts_with(&path)) {
                                    status.evaluated += c.link.count;
                                } else {
                                    stack.push((path, c.link))
                                }
                            }
                        }
                        Node::Leaf(items) => {
                            let source = fetch.last_source;
                            let root = candidate.take();
                            if rank_remote {
                                if let Some((hits, covered)) =
                                    groups.rank(self, &mut fetch, root.as_ref(), &prefix, &items, &mut stack)
                                {
                                    status.peer_evaluated += covered;
                                    hits.into_iter().for_each(&mut visit);
                                    continue;
                                }
                            }
                            if let Some(id) = exact {
                                for item in items {
                                    if matches!(item,Item::File{id:i,..} if id==i) {
                                        match read(&mut fetch, &item, self.config) {
                                            Err(_) => {
                                                status.missing(&prefix, 1);
                                                continue;
                                            }
                                            Ok(row) if self.query.matches(&row, &self.config.schema) => visit(row),
                                            Ok(_) => {}
                                        }
                                    }
                                    status.evaluated += 1;
                                }
                            } else {
                                batch.push(Partition { prefix, items, source });
                            }
                        }
                    }
                }
                let count = batch.len();
                for ((submit, _), job) in lanes.iter().zip(batch) {
                    submit.send(job).map_err(|_| "Search worker stopped")?;
                }
                for (_, answers) in lanes.iter().take(count) {
                    let (prefix, hits, local, remote, missing) = answers.recv().map_err(|_| "Search worker stopped")?;
                    status.evaluated += local;
                    status.peer_evaluated += remote;
                    if missing > 0 {
                        status.missing(&prefix, missing)
                    }
                    for hit in hits {
                        visit(hit)
                    }
                }
            }
            Ok(status)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Nova;
    #[test]
    fn malformed_or_stale_inventories_do_not_route_queries() {
        for (data, count) in [(&[1, 0][..], 2), (&[0, 0], 2), (&[1], 1), (&[0], 0)] {
            assert!(validate_positions(data, count).is_err())
        }
        assert!(validate_positions(&[0, 2, 7], 8).is_ok());
        let req = |b| {
            encode(&Request::Have { nonce: ByteBuf::from(vec![b; 16]), prefix: "ef".into(), content: true }).unwrap()
        };
        assert_ne!(proof(&[1; 32], &req(4)), proof(&[2; 32], &req(4)));
        assert_ne!(proof(&[1; 32], &req(4)), proof(&[1; 32], &req(5)));
        assert!(protocol::decode::<Request>(&vec![0x81; 256]).is_err());
        assert!(protocol::decode::<Request>(&[0x9b, 255, 255, 255, 255, 255, 255, 255, 255]).is_err());
    }

    fn published(base: &std::path::Path, files: usize) -> (Nova, crate::Published) {
        let owner = Nova::open(base.join("owner")).unwrap();
        owner.generate_key("K", None).unwrap();
        let id = owner.create_index("Shared").unwrap().id;
        for i in 0..files {
            let file = base.join(format!("f{i}"));
            std::fs::write(&file, [i as u8; 100]).unwrap();
            owner.add_files(&id, &[file], &Default::default()).unwrap();
        }
        let v = owner.publish(&id, "K", None).unwrap();
        (owner, v)
    }

    #[test]
    fn a_receipt_names_exactly_one_leaf() {
        let home = tempfile::tempdir().unwrap();
        let (owner, v) = published(home.path(), 3);
        let token = topic(&parse_hash(&v.id).unwrap());
        let send = |prefix: &str| {
            let holder = ByteBuf::from(vec![7; 16]);
            let request =
                Request::Receipt { prefix: prefix.into(), content: true, holder, positions: ByteBuf::from(vec![0]) };
            respond(&owner.files, &token, &encode(&request).unwrap()).map(|_| ())
        };
        let (directory, _) = protocol::catalog(&owner.files, &v.id).unwrap();
        let mut local = Fetcher::new(owner.files.clone(), vec![]);
        let mut level = vec![String::new()];
        let leaf = loop {
            let found = level.iter().find(|p| locate(&mut local, directory.content.clone(), p, true).is_ok());
            if let Some(p) = found {
                break p.clone();
            }
            level = level.iter().flat_map(|p| "0123456789abcdef".chars().map(move |c| format!("{p}{c}"))).collect();
            assert!(level.len() <= 4096);
        };
        send(&leaf).unwrap();
        for extra in ["0", "a", "00", "abc"] {
            assert_eq!(send(&format!("{leaf}{extra}")), Err("Receipt is not for a whole leaf".into()));
        }
    }

    #[test]
    fn root_follow_reads_only_the_latest_directory_even_from_a_follower() {
        use crate::FetchOutcome;
        let home = tempfile::tempdir().unwrap();
        let (owner, first) = published(home.path(), 1);
        let id = owner.indexes().unwrap().remove(0).id;
        let mut last = first.clone();
        for i in 1..=2 {
            let path = home.path().join(format!("new{i}"));
            std::fs::write(&path, [i]).unwrap();
            owner.add_files(&id, &[path], &Default::default()).unwrap();
            last = owner.publish(&id, "K", None).unwrap();
        }
        let server = owner.serve_direct().unwrap();
        let connect = |name: &str, port| {
            let mut node = Nova::open(home.path().join(name)).unwrap();
            node.set_peers(vec![([127, 0, 0, 1], port).into()]);
            node
        };
        let mirror = connect("mirror", server.port);
        assert!(matches!(mirror.fetch(&first.index_id, None, |_, _| {}).unwrap(), FetchOutcome::NeedsTrust { .. }));
        assert!(mirror.followed().unwrap().is_empty());
        let FetchOutcome::Done { index } = mirror.fetch(&first.index_id, Some(&first.signer), |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert_eq!((&index.id, index.seq, index.file_count), (&last.id, 2, 3));
        assert!(!mirror.files.has(&parse_hash(&first.directory).unwrap()));
        let past = mirror.history_entries(&mirror.history_order().unwrap()).unwrap();
        assert_eq!(past[0].as_ref().unwrap().as_ref().ok().unwrap().index_id.as_ref(), Some(&first.index_id));
        drop(server);

        let server = mirror.serve_direct().unwrap();
        let reader = connect("reader", server.port);
        let FetchOutcome::Done { index } = reader.fetch_light(&first.index_id, Some(&first.signer)).unwrap() else {
            panic!()
        };
        assert_eq!((&index.id, index.seq), (&last.id, 2));
        assert!(reader.followed().unwrap()[0].light);
        let FetchOutcome::Done { index } = reader.fetch(&first.index_id, None, |_, _| {}).unwrap() else { panic!() };
        assert_eq!(index.id, last.id);
        assert!(!reader.followed().unwrap()[0].light);
        assert_eq!(reader.search(None, "", 10, 0).unwrap().hits.len(), 3);
        assert!(!reader.files.has(&parse_hash(&first.directory).unwrap()));
    }

    #[test]
    fn a_head_is_fetched_from_any_peer_that_claims_it() {
        use std::net::Ipv4Addr;
        let home = tempfile::tempdir().unwrap();
        let (owner, first) = published(home.path(), 1);
        let index = owner.indexes().unwrap().remove(0).id;
        let served = owner.serve_direct().unwrap();
        let mut mirror = Nova::open(home.path().join("mirror")).unwrap();
        mirror.set_peers(vec![(Ipv4Addr::LOCALHOST, served.port).into()]);
        let extra = home.path().join("late");
        std::fs::write(&extra, b"late").unwrap();
        owner.add_files(&index, &[extra], &Default::default()).unwrap();
        let second = owner.publish(&index, "K", None).unwrap();
        mirror.fetch_light(&second.id, Some(&second.signer)).unwrap();
        let liar = mirror.serve_direct().unwrap();
        mirror.files.heads.refresh(mirror.files.base());
        let mut reader = Nova::open(home.path().join("reader")).unwrap();
        reader.set_peers([liar.port, served.port].map(|p| (Ipv4Addr::LOCALHOST, p).into()).to_vec());
        for path in find(mirror.files.base(), &second.id) {
            std::fs::remove_file(path).unwrap();
        }
        let outcome = reader.follow_for_replication(&first.index_id, Some(&first.signer)).unwrap();
        let crate::FetchOutcome::Done { index } = outcome else { panic!("the signer was approved") };
        assert_eq!((index.id, index.seq), (second.id, 1));
    }

    fn find(dir: &std::path::Path, name: &str) -> Vec<std::path::PathBuf> {
        let mut out = vec![];
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                out.extend(find(&e.path(), name));
            } else if e.file_name().to_string_lossy().starts_with(name) {
                out.push(e.path());
            }
        }
        out
    }
}
