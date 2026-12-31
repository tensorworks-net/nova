use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::discovery::{Discovery, SyncEvent, SyncHooks, SyncKind, Want};
use crate::files::{parse_hash, FileStore, RangeSource};
use crate::index::{self, Manifest};
use crate::net::{Endpoint, Fetcher};
use crate::protocol;

#[derive(Serialize, Clone, Debug)]
pub struct IndexUpdate {
    pub index_id: String,
    pub seq: u64,
    pub version: String,
    pub name: String,
    pub from_peer: String,
}

pub(crate) mod cache;
pub(crate) use cache::Cache;

#[derive(Clone)]
struct LocalHead {
    index_id: String,
    alias: String,
    seq: u64,
    head: String,
    signer: String,
    own: bool,
}

pub fn topic(index_id: &str) -> String {
    let id = parse_hash(index_id).unwrap_or_default();
    hex::encode(blake3::derive_key("nova gossip topic v1", &id))
}

/// XOR with the sequence-specific pad also recovers the head.
pub fn seal_head(index_id: &str, seq: u64, head: &str) -> String {
    let id = parse_hash(index_id).unwrap_or_default();
    let head = parse_hash(head).unwrap_or_default();
    let key = blake3::derive_key("nova gossip head v1", &id);
    let pad = blake3::keyed_hash(&key, &seq.to_le_bytes());
    let sealed: Vec<u8> = head.iter().zip(pad.as_bytes()).map(|(h, p)| h ^ p).collect();
    hex::encode(sealed)
}

fn want(alias: &str, seq: u64, head: &str) -> Want {
    Want { topic: topic(alias), seq, head: seal_head(alias, seq, head), public: true, urgent: false }
}

pub(crate) const RETRY: Duration = Duration::from_secs(30);
/// A peer that could not be reached gets another chance sooner, at first.
const SOON: Duration = Duration::from_secs(4);
const MAX_CHECKS: usize = 32;
const MAX_CHECKS_PER_HOST: usize = 8;

#[derive(Default)]
struct Checks {
    active: HashMap<IpAddr, usize>,
    /// When a peer may be asked about an index again, and how often that failed in a row.
    failed: HashMap<(String, String), (Instant, u32)>,
    /// Indexes with an update that could not be fetched, and when to ask everyone for it.
    owed: HashMap<String, Instant>,
}

impl Checks {
    fn note(&mut self, peer: String, index: String, result: Result<(), String>) {
        let key = (peer, index);
        let Err(error) = result else {
            self.failed.remove(&key);
            self.owed.remove(&key.1);
            return;
        };
        let failures = self.failed.get(&key).map_or(0, |(_, n)| *n);
        // Lies wait the full time.
        let wait = if error.starts_with("invalid") { RETRY } else { RETRY.min(SOON * (1 << failures.min(4))) };
        let until = Instant::now() + wait;
        // A peer that never delivers is left to the regular announcements.
        if !error.starts_with("invalid") && failures < 6 {
            self.owed.insert(key.1.clone(), until);
        }
        self.failed.insert(key, (until, failures + 1));
    }

    /// Indexes whose update is due for another attempt.
    fn due(&mut self) -> Vec<String> {
        let now = Instant::now();
        self.owed.extract_if(|_, at| *at <= now).map(|(id, _)| id).collect()
    }
}

struct Check(Arc<SyncEngine>, IpAddr);
impl Drop for Check {
    fn drop(&mut self) {
        let mut checks = self.0.checks.lock().unwrap();
        if let Some(n) = checks.active.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                checks.active.remove(&self.1);
            }
        }
    }
}

/// About how many holders answer a stale `WANT` at first. Everyone at once could bury a peer in a large network.
const REPLIES: usize = 8;

/// Who asked with an old head, and how often lately.
#[derive(Default)]
struct Replies(HashMap<(SocketAddr, String), (u32, Instant)>);

impl Replies {
    /// Whether this node should answer. Each repetition makes that four times as likely, since the peer may still
    /// have no answer if few others hold the index.
    fn due(&mut self, ev: &SyncEvent, company: usize) -> bool {
        if company <= REPLIES {
            return true;
        }
        if self.0.len() >= 4096 {
            self.0.retain(|_, (_, at)| at.elapsed() < RETRY);
        }
        let mut asked = 0;
        if self.0.len() < 4096 {
            let entry = self.0.entry((ev.from, ev.topic.clone())).or_insert((0, Instant::now()));
            if entry.1.elapsed() >= RETRY {
                entry.0 = 0;
            }
            asked = entry.0;
            *entry = (asked + 1, Instant::now());
        }
        let expected = REPLIES << (2 * asked.min(5));
        rand::random::<f64>() * (company as f64) < expected as f64
    }
}

struct Pulling<'a>(&'a SyncEngine, String);
impl Drop for Pulling<'_> {
    fn drop(&mut self) {
        self.0.in_progress.lock().unwrap().remove(&self.1);
    }
}

pub struct SyncEngine {
    data_dir: PathBuf,
    files: FileStore,
    discovery: OnceLock<Arc<Discovery>>,
    notify: Box<dyn Fn(IndexUpdate) + Send + Sync>,
    in_progress: Mutex<HashSet<String>>,
    checks: Mutex<Checks>,
    pulls: Mutex<Option<Vec<thread::JoinHandle<()>>>>,
    rotation: Mutex<cache::Rotation>,
    replies: Mutex<Replies>,
}

impl SyncEngine {
    pub fn new(data_dir: PathBuf, files: FileStore, notify: Box<dyn Fn(IndexUpdate) + Send + Sync>) -> Arc<Self> {
        files.heads.refresh(&data_dir);
        Arc::new(Self {
            data_dir,
            files,
            discovery: OnceLock::new(),
            notify,
            in_progress: Mutex::default(),
            checks: Mutex::default(),
            pulls: Mutex::new(Some(vec![])),
            rotation: Mutex::default(),
            replies: Mutex::default(),
        })
    }

    pub fn attach(&self, discovery: Arc<Discovery>) {
        let _ = self.discovery.set(discovery);
    }

    #[cfg(test)]
    pub fn hooks(self: &Arc<Self>) -> SyncHooks {
        let wants = Arc::downgrade(self);
        let on_message = Arc::downgrade(self);
        SyncHooks {
            wants: Arc::new(move |moved| wants.upgrade().map(|e| e.announcements(moved)).unwrap_or_default()),
            on_message: Arc::new(move |ev| {
                if let Some(engine) = on_message.upgrade() {
                    engine.handle(ev)
                }
            }),
        }
    }

    pub(crate) fn announcements(&self, moved: bool) -> Vec<Want> {
        let current = self.files.heads.refresh(&self.data_dir);
        let mut rotation = self.rotation.lock().unwrap();
        if moved {
            rotation.restart();
        }
        let mut wants = rotation.next(current);
        drop(rotation);
        // Nobody may mention a missed update again for minutes, so ask. Peers answer an old head with theirs.
        let due = self.checks.lock().unwrap().due();
        for local in due.iter().filter_map(|id| self.local_head(id)) {
            let again = Want { urgent: true, ..want(&local.alias, local.seq, &local.head) };
            wants.retain(|w| w.topic != again.topic);
            wants.push(again);
        }
        for want in &mut wants {
            want.public = self.files.peering.is_none();
        }
        wants
    }

    #[cfg(test)]
    pub fn wants(&self) -> Vec<Want> {
        self.files.heads.refresh(&self.data_dir).wants.clone()
    }

    fn local_head(&self, index_id: &str) -> Option<LocalHead> {
        let alias = hex::encode(self.files.alias(&parse_hash(index_id)?));
        self.files.heads.refresh(&self.data_dir).lookup(&topic(&alias))
    }

    pub fn handle(self: &Arc<Self>, ev: SyncEvent) {
        let Some(local) = self.files.heads.snapshot().lookup(&ev.topic) else {
            return;
        };
        if ev.peer_id.is_empty() && ev.seq >= local.seq {
            return;
        }
        let head = seal_head(&local.alias, ev.seq, &ev.head);
        if ev.seq == local.seq && head == local.head {
            if let Some(v) = parse_hash(&head) {
                self.files.routes.note(v, false, "", ev.block_addr);
            }
            return;
        }
        if ev.seq > local.seq && head != local.head {
            if local.own || ev.seq > index::MAX_CHAIN_LEN {
                return;
            }
            if self.in_progress.lock().unwrap().contains(&local.index_id) {
                return;
            }
            let Some(check) = self.admit(&ev, &local.index_id) else { return };
            let engine = Arc::clone(self);
            let mut guard = self.pulls.lock().unwrap();
            let Some(pulls) = guard.as_mut() else { return };
            pulls.retain(|p| !p.is_finished());
            if let Ok(worker) = thread::Builder::new().name("nova-sync-pull".into()).spawn(move || {
                let result = engine.update(&local, &ev, &head, check);
                engine.checks.lock().unwrap().note(ev.peer_id, local.index_id, result);
            }) {
                pulls.push(worker);
            }
        } else if ev.seq < local.seq && ev.kind == SyncKind::Want {
            if let Some(discovery) = self.discovery.get() {
                // A stranger asks its few peers one by one, and nothing is kept about it.
                if ev.peer_id.is_empty() || self.replies.lock().unwrap().due(&ev, discovery.company()) {
                    discovery.send_have(ev.from, &want(&local.alias, local.seq, &local.head));
                }
            }
        }
    }

    fn admit(self: &Arc<Self>, ev: &SyncEvent, index_id: &str) -> Option<Check> {
        let ip = ev.from.ip();
        let mut checks = self.checks.lock().unwrap();
        let now = Instant::now();
        checks.failed.retain(|_, (until, _)| now < *until + RETRY);
        if checks.failed.len() >= 4096
            || checks.failed.get(&(ev.peer_id.clone(), index_id.to_owned())).is_some_and(|(until, _)| now < *until)
            || checks.active.values().sum::<usize>() >= MAX_CHECKS
            || checks.active.get(&ip).is_some_and(|n| *n >= MAX_CHECKS_PER_HOST)
        {
            return None;
        }
        *checks.active.entry(ip).or_default() += 1;
        Some(Check(Arc::clone(self), ip))
    }

    /// Verify the announcer's head before reserving the pull slot.
    fn update(&self, local: &LocalHead, ev: &SyncEvent, head: &str, check: Check) -> Result<(), String> {
        if !crate::replication::follows(&self.data_dir, &local.index_id) {
            return Ok(());
        }
        let hash = parse_hash(head).ok_or("bad version hash")?;
        let bytes = Fetcher::new(self.files.clone(), vec![ev.block_addr]).block(&hash)?;
        let manifest = Manifest::decode(&bytes)?;
        manifest.verify()?;
        if manifest.seq != ev.seq
            || manifest.signer_hex() != local.signer
            || hex::encode(manifest.index_id_or(&hash)?) != local.index_id
        {
            return Err("invalid: announced head is not a version of this index".into());
        }
        drop(check);
        if !self.in_progress.lock().unwrap().insert(local.index_id.clone()) {
            return Ok(());
        }
        let _pulling = Pulling(self, local.index_id.clone());
        if self.local_head(&local.index_id).is_none_or(|now| now.seq >= ev.seq) {
            return Ok(());
        }
        self.pull(&local.index_id, head, ev.block_addr, &ev.peer_id).map(|_| ())
    }

    pub fn pull(
        &self,
        index_id: &str,
        head_hex: &str,
        from: impl Into<Endpoint>,
        peer_id: &str,
    ) -> Result<IndexUpdate, String> {
        let head_hash = parse_hash(head_hex).ok_or("bad version hash")?;
        let local = self.local_head(index_id).ok_or("not a followed index")?;
        if !crate::replication::follows(&self.data_dir, index_id) {
            return Err("Updates paused".into());
        }
        if local.own {
            return Err("own indexes are not updated from the network".into());
        }

        let from = from.into();
        let mut peers = vec![from];
        if let Some(discovery) = self.discovery.get() {
            peers.extend(
                discovery
                    .block_addrs()
                    .into_iter()
                    .filter(|a| *a != from && (!a.internet || self.files.peering.is_none())),
            );
        }
        let mut fetcher = Fetcher::new(self.files.clone(), peers).routed(head_hash);

        let bytes = fetcher.block(&head_hash)?;
        let manifest = Manifest::decode(&bytes)?;
        manifest.verify()?;
        if manifest.signer_hex() != local.signer || hex::encode(manifest.index_id_or(&head_hash)?) != index_id {
            return Err("invalid: manifest belongs to a different index or signer".into());
        }
        let mut extends = false;
        let chain = index::verify_chain(&manifest, &head_hash, &mut |hash| {
            extends |= hex::encode(hash) == local.head;
            self.files.fetch_small(&mut fetcher, hash).map_err(|e| e.to_string())
        })?;
        if !extends && chain.seq > local.seq {
            return Err("invalid: version does not extend the followed head".into());
        }
        if !self.files.has(&head_hash) {
            self.files.import_bytes(&bytes).map_err(protocol::err)?;
        }
        if chain.index_id != index_id {
            return Err("manifest belongs to a different index".into());
        }
        if chain.signer != local.signer {
            return Err("invalid: signed by a different key than this index's known signer".into());
        }
        if chain.seq <= local.seq {
            return Err(format!("version {} is not newer than our {}", chain.seq, local.seq));
        }

        let known = index::known_index(&self.data_dir, index_id)?.ok_or("No longer followed")?;
        if known.light {
            protocol::header(&mut fetcher, &self.files, &manifest)?;
        } else {
            fetch_index_contents(&mut fetcher, &self.files, &self.data_dir, head_hex, &manifest, &mut |_, _| {})?;
        }
        index::advance_followed(&self.data_dir, &chain, head_hex)?;
        if let Some(peer) = fetcher.last_source {
            self.files.routes.note(head_hash, false, "", peer);
        }

        let update = IndexUpdate {
            index_id: chain.index_id,
            seq: chain.seq,
            version: head_hex.to_string(),
            name: chain.name,
            from_peer: peer_id.to_string(),
        };
        (self.notify)(update.clone());
        Ok(update)
    }
}

pub struct SyncSet {
    public: Arc<SyncEngine>,
    realms: Mutex<HashMap<PathBuf, Arc<SyncEngine>>>,
    notify: Arc<dyn Fn(IndexUpdate) + Send + Sync>,
}

impl SyncSet {
    pub fn new(files: FileStore, notify: impl Fn(IndexUpdate) + Send + Sync + 'static) -> Arc<Self> {
        let notify: Arc<dyn Fn(IndexUpdate) + Send + Sync> = Arc::new(notify);
        Arc::new(Self { public: Self::engine(files, &notify), realms: Mutex::default(), notify })
    }

    fn engine(files: FileStore, notify: &Arc<dyn Fn(IndexUpdate) + Send + Sync>) -> Arc<SyncEngine> {
        let notify = notify.clone();
        SyncEngine::new(files.base().to_owned(), files, Box::new(move |update| notify(update)))
    }

    pub fn attach(&self, discovery: Arc<Discovery>) {
        self.public.attach(discovery);
    }

    pub(crate) fn drain(&self) {
        let mut engines = vec![self.public.clone()];
        engines.extend(self.realms.lock().unwrap().values().cloned());
        let mut running = vec![];
        for engine in engines {
            running.extend(engine.pulls.lock().unwrap().take().unwrap_or_default());
        }
        for worker in running {
            let _ = worker.join();
        }
    }

    fn announcements(&self, moved: bool) -> Vec<Want> {
        let stores = self.public.files.realms.as_ref().map(|r| r.list()).unwrap_or_default();
        let engines = {
            let mut realms = self.realms.lock().unwrap();
            realms.retain(|base, _| stores.iter().any(|s| s.base() == base));
            for store in stores {
                realms.entry(store.base().to_owned()).or_insert_with(|| {
                    let engine = Self::engine(store, &self.notify);
                    if let Some(discovery) = self.public.discovery.get() {
                        engine.attach(discovery.clone());
                    }
                    engine
                });
            }
            realms.values().cloned().collect::<Vec<_>>()
        };
        let mut wants = self.public.announcements(moved);
        wants.extend(engines.iter().flat_map(|e| e.announcements(moved)));
        wants
    }

    fn handle(&self, ev: SyncEvent) {
        if ev.block_addr.internet {
            return self.public.handle(ev);
        }
        let engines = self.realms.lock().unwrap().values().cloned().collect::<Vec<_>>();
        for engine in engines {
            engine.handle(ev.clone());
        }
        self.public.handle(ev);
    }

    pub fn hooks(self: &Arc<Self>) -> SyncHooks {
        let wants = Arc::downgrade(self);
        let on_message = Arc::downgrade(self);
        SyncHooks {
            wants: Arc::new(move |moved| wants.upgrade().map(|e| e.announcements(moved)).unwrap_or_default()),
            on_message: Arc::new(move |ev| {
                if let Some(set) = on_message.upgrade() {
                    set.handle(ev)
                }
            }),
        }
    }
}

pub type FetchProgress<'a> = dyn FnMut(u64, u64) + 'a;

/// Rebuild the local database only from verified metadata.
pub fn fetch_index_contents(
    source: &mut dyn RangeSource,
    files: &FileStore,
    data_dir: &Path,
    version_hex: &str,
    manifest: &Manifest,
    progress: &mut FetchProgress<'_>,
) -> Result<PathBuf, String> {
    let (directory, config) = protocol::header(source, files, manifest)?;
    if !config.reader.readable() {
        return Err(crate::access::NO_KEY.into());
    }
    let final_path = index::fetched_file(data_dir, version_hex);
    fs::create_dir_all(final_path.parent().expect("fetched dir")).map_err(protocol::err)?;
    // Private profiles already have a long path. Leave room for SQLite's
    // journal on Windows while keeping the rename on the same filesystem.
    let part_path = final_path.with_file_name(format!(".part-{:032x}", rand::random::<u128>()));
    let built = (|| -> Result<(), String> {
        index::create(&part_path, &manifest.name)?;
        let mut conn = index::open_rw(&part_path)?;
        let tx = conn.transaction().map_err(protocol::err)?;
        protocol::set_config(&tx, &config)?;
        let mut done = 0;
        progress(0, manifest.count);
        protocol::walk_metadata(source, files, &config, &directory.metadata, "", &mut |f| {
            index::insert(&tx, &f)?;
            done += 1;
            progress(done, manifest.count);
            Ok(())
        })?;
        tx.commit().map_err(protocol::err)?;
        drop(conn);
        fs::rename(&part_path, &final_path).map_err(protocol::err)
    })();
    if let Err(e) = built {
        let _ = fs::remove_file(&part_path);
        return Err(e);
    }
    Ok(final_path)
}

pub fn rebuild_search_dbs(data_dir: &Path, files: &FileStore) -> Result<usize, String> {
    let mut rebuilt = 0;
    for known in index::known_indexes(data_dir)? {
        if known.light {
            continue;
        }
        let path = index::fetched_file(data_dir, &known.version);
        if path.is_file() && index::meta(&path).is_ok() && !index::lacks_index_ids(&path) {
            continue;
        }
        let Some(hash) = parse_hash(&known.version) else { continue };
        let Some(bytes) = files.get(&hash).map_err(|e| e.to_string())? else { continue };
        let Ok(manifest) = Manifest::decode(&bytes) else { continue };
        let mut local = files.clone();
        if fetch_index_contents(&mut local, files, data_dir, &known.version, &manifest, &mut |_, _| {}).is_ok() {
            rebuilt += 1;
        }
    }
    Ok(rebuilt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::FileManifest;
    use crate::files::{hash_bytes as hash_block, Hash};
    use crate::index::{ChainInfo, FETCHED_DIR};
    use crate::net::Server;
    use ed25519_dalek::SigningKey;
    use rand::rngs::OsRng;
    use serde_json::Map;
    use std::net::Ipv4Addr;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-sync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files_in(dir: &Path) -> FileStore {
        FileStore::open(&dir.join("files")).unwrap()
    }

    fn file(name: &str, root: u8, size: u64) -> FileManifest {
        FileManifest::new(name, &[root; 32], size, &Map::new())
    }

    #[test]
    fn a_crowd_of_holders_answers_in_part_and_then_more() {
        let from = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        let ev = SyncEvent {
            kind: SyncKind::Want,
            peer_id: String::new(),
            from,
            block_addr: from.into(),
            topic: "t".into(),
            seq: 0,
            head: String::new(),
        };
        let mut small = Replies::default();
        assert!((0..5).all(|_| small.due(&ev, REPLIES)), "a small network always answers");
        let mut crowd: Vec<_> = (0..1000).map(|_| Replies::default()).collect();
        let mut round = || crowd.iter_mut().map(|r| usize::from(r.due(&ev, 1000))).sum::<usize>();
        let rounds: Vec<_> = (0..5).map(|_| round()).collect();
        assert!((1..40).contains(&rounds[0]) && rounds[1] < 100 && rounds[4] == 1000, "{rounds:?}");
    }

    fn publisher(name: &str, key: &SigningKey) -> (Server, FileStore, SocketAddr, Hash, Manifest, Hash, Manifest) {
        let dir = temp_dir(name);
        let store = files_in(&dir);
        let (list0, count0) = protocol::build_index(&store, &[]).unwrap();
        let v0 = Manifest::genesis("Photos", &list0, count0, key);
        let (h0, _) = store.import_bytes(&v0.encode()).unwrap();

        let (list1, count1) = protocol::build_index(&store, &[Some(file("a.txt", 1, 5))]).unwrap();
        let v1 = Manifest::next(&v0, &h0, "Photos", &list1, count1, key).unwrap();
        let (h1, _) = store.import_bytes(&v1.encode()).unwrap();

        let server = Server::start(store.clone()).unwrap();
        let port = server.port;
        (server, store, SocketAddr::from((Ipv4Addr::LOCALHOST, port)), h0, v0, h1, v1)
    }

    #[test]
    fn pulls_validates_and_records_a_newer_version() {
        let key = SigningKey::generate(&mut OsRng);
        let (_server, _pub_store, pub_addr, h0, _v0, h1, _v1) = publisher("pub", &key);
        let index_id = hex::encode(h0);
        let signer = hex::encode(key.verifying_key().to_bytes());

        let dir = temp_dir("follower");
        index::remember_index(
            &dir,
            &ChainInfo { index_id: index_id.clone(), seq: 0, signer: signer.clone(), name: "Photos".into() },
            &index_id,
            "Photos",
        )
        .unwrap();
        let notified: Arc<Mutex<Vec<IndexUpdate>>> = Arc::default();
        let engine = SyncEngine::new(
            dir.clone(),
            files_in(&dir),
            Box::new({
                let notified = Arc::clone(&notified);
                move |u| notified.lock().unwrap().push(u)
            }),
        );
        assert_eq!(engine.wants(), vec![want(&index_id, 0, &index_id)]);

        let update = engine.pull(&index_id, &hex::encode(h1), pub_addr, "peer").unwrap();
        assert_eq!(update.seq, 1);
        assert_eq!(update.name, "Photos");
        assert_eq!(notified.lock().unwrap().len(), 1);
        let known = index::known_index(&dir, &index_id).unwrap().unwrap();
        assert_eq!(known.seq, 1);
        assert_eq!(known.version, hex::encode(h1));
        let fetched = dir.join(FETCHED_DIR).join(format!("{}.sqlite", hex::encode(h1)));
        let files = index::list_files(&fetched, 10).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].root.as_deref(), Some(hex::encode([1u8; 32]).as_str()));
        assert_eq!(index::meta(&fetched).unwrap().name, "Photos");
        let follower_store = files_in(&dir);
        assert!(follower_store.has(&_v1.directory_hash().unwrap()));
        assert_eq!(engine.wants()[0].seq, 1);

        assert!(engine.pull(&index_id, &hex::encode(h1), pub_addr, "peer").is_err());
        assert!(engine.pull(&index_id, &hex::encode(h0), pub_addr, "peer").is_err());

        assert_eq!(rebuild_search_dbs(&dir, &follower_store).unwrap(), 0);
        fs::write(&fetched, b"garbage").unwrap();
        assert_eq!(rebuild_search_dbs(&dir, &follower_store).unwrap(), 1);
        assert_eq!(index::list_files(&fetched, 10).unwrap().len(), 1);
        fs::remove_file(&fetched).unwrap();
        assert_eq!(rebuild_search_dbs(&dir, &follower_store).unwrap(), 1);
        assert_eq!(index::meta(&fetched).unwrap().name, "Photos");
    }

    #[test]
    fn gossip_hides_index_id_and_head() {
        let index_id = hex::encode(hash_block(b"genesis"));
        let head = hex::encode(hash_block(b"v3"));
        let other = hex::encode(hash_block(b"other genesis"));

        assert_eq!(topic(&index_id), topic(&index_id));
        assert_ne!(topic(&index_id), topic(&other));
        assert_ne!(topic(&index_id), index_id);
        assert_eq!(topic(&index_id).len(), 64);

        let sealed = seal_head(&index_id, 3, &head);
        assert_eq!(sealed.len(), 64);
        assert_ne!(sealed, head);
        assert_eq!(seal_head(&index_id, 3, &sealed), head);
        assert_ne!(seal_head(&other, 3, &sealed), head);
        assert_ne!(seal_head(&index_id, 4, &sealed), head);
        assert_ne!(seal_head(&index_id, 3, &head), seal_head(&index_id, 4, &head));

        let w = want(&index_id, 0, &index_id);
        assert_ne!(w.topic, index_id);
        assert_ne!(w.head, index_id);
        assert_eq!(seal_head(&index_id, 0, &w.head), index_id);
    }

    #[test]
    fn gossip_for_an_unheld_index_is_ignored() {
        let key = SigningKey::generate(&mut OsRng);
        let (_server, _pub_store, pub_addr, h0, _v0, h1, _v1) = publisher("pub3", &key);
        let index_id = hex::encode(h0);

        let dir = temp_dir("bystander");
        let notified: Arc<Mutex<Vec<IndexUpdate>>> = Arc::default();
        let engine = SyncEngine::new(
            dir.clone(),
            files_in(&dir),
            Box::new({
                let notified = Arc::clone(&notified);
                move |u| notified.lock().unwrap().push(u)
            }),
        );
        assert!(engine.wants().is_empty());

        let sealed = want(&index_id, 1, &hex::encode(h1));
        engine.handle(SyncEvent {
            kind: SyncKind::Have,
            peer_id: "peer".into(),
            from: pub_addr,
            block_addr: pub_addr.into(),
            topic: sealed.topic,
            seq: 1,
            head: sealed.head,
        });
        thread::sleep(std::time::Duration::from_millis(300));
        assert!(notified.lock().unwrap().is_empty());
        assert!(index::known_index(&dir, &index_id).unwrap().is_none());
        assert!(engine.in_progress.lock().unwrap().is_empty());
    }

    #[test]
    fn a_bogus_head_does_not_block_a_real_update() {
        let key = SigningKey::generate(&mut OsRng);
        let (_server, _store, addr, h0, v0, h1, _) = publisher("bogus-pub", &key);
        let index_id = hex::encode(h0);
        let dir = temp_dir("bogus-follower");
        let info = ChainInfo { index_id: index_id.clone(), seq: 0, signer: v0.signer_hex(), name: "Photos".into() };
        index::remember_index(&dir, &info, &index_id, "Photos").unwrap();
        let updates: Arc<Mutex<Vec<IndexUpdate>>> = Arc::default();
        let engine = SyncEngine::new(
            dir.clone(),
            files_in(&dir),
            Box::new({
                let updates = Arc::clone(&updates);
                move |u| updates.lock().unwrap().push(u)
            }),
        );
        let silent = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let event = |peer: &str, at: SocketAddr, seq, head: &Hash| {
            let sealed = want(&index_id, seq, &hex::encode(head));
            SyncEvent {
                kind: SyncKind::Have,
                peer_id: peer.into(),
                from: at,
                block_addr: at.into(),
                topic: sealed.topic,
                seq,
                head: sealed.head,
            }
        };
        let stall = silent.local_addr().unwrap();
        engine.handle(event("evil", stall, 99, &[9; 32]));
        engine.handle(event("evil", stall, index::MAX_CHAIN_LEN + 1, &[9; 32]));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(engine.checks.lock().unwrap().active.values().sum::<usize>(), 1);
        assert!(engine.in_progress.lock().unwrap().is_empty());
        let start = Instant::now();
        engine.handle(event("good", addr, 1, &h1));
        while updates.lock().unwrap().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(3), "the update waited for the bogus head");
            thread::sleep(Duration::from_millis(20));
        }
        while !engine.in_progress.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(5));
        }
        engine.handle(event("liar", addr, 7, &h1));
        let failed = |peer: &str| {
            let key = (peer.to_owned(), index_id.clone());
            engine.checks.lock().unwrap().failed.contains_key(&key)
        };
        while !failed("liar") || !failed("evil") {
            assert!(start.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.admit(&event("evil", stall, 99, &[9; 32]), &index_id).is_none());
        assert!(engine.admit(&event("good", addr, 99, &[9; 32]), &index_id).is_some());
        assert_eq!(engine.wants()[0].seq, 1);
    }

    #[test]
    fn light_subscription_pauses_then_updates_without_pulling_a_mirror() {
        let key = SigningKey::generate(&mut OsRng);
        let (_server, _store, addr, genesis, m, head, new) = publisher("light-update", &key);
        let dir = temp_dir("light-replica");
        let mut n = crate::Nova::open(&dir).unwrap();
        n.set_peers(vec![addr]);
        let id = hex::encode(genesis);
        n.fetch_light(&id, Some(&m.signer_hex())).unwrap();
        let engine = SyncEngine::new(dir.clone(), n.files.clone(), Box::new(|_| {}));
        let policy = crate::replication::Policy { follow: false, metadata: false, ..Default::default() };
        n.replicate(&id, policy.clone()).unwrap();
        let version = hex::encode(head);
        assert!(engine.pull(&id, &version, addr, "publisher").is_err());
        assert_eq!(n.followed().unwrap()[0].version, id);
        n.replicate(&id, crate::replication::Policy { follow: true, ..policy }).unwrap();
        engine.pull(&id, &version, addr, "publisher").unwrap();
        assert_eq!(n.followed().unwrap()[0].version, version);
        assert!(!dir.join(FETCHED_DIR).exists());
        assert!(n.files.has(&new.directory_hash().unwrap()));
        let d = protocol::catalog(&n.files, &version).unwrap().0;
        assert!(!n.files.has(&d.metadata.hash().unwrap()));
    }

    #[test]
    fn gossip_delivers_a_new_version_end_to_end() {
        use crate::index::Published;
        use std::time::{Duration, Instant};

        let key = SigningKey::generate(&mut OsRng);
        let signer = hex::encode(key.verifying_key().to_bytes());

        let a_dir = temp_dir("gossip-a");
        let a_store = files_in(&a_dir);
        let local_id = "0123456789abcdef";
        fs::create_dir_all(index::indexes_dir(&a_dir)).unwrap();
        index::create(&index::local_index_file(&a_dir, local_id), "Gossip").unwrap();
        let (list0, count0) = protocol::build_index(&a_store, &[]).unwrap();
        let v0 = Manifest::genesis("Gossip", &list0, count0, &key);
        let (h0, _) = a_store.import_bytes(&v0.encode()).unwrap();
        let (list1, count1) = protocol::build_index(&a_store, &[Some(file("new.txt", 2, 7))]).unwrap();
        let v1 = Manifest::next(&v0, &h0, "Gossip", &list1, count1, &key).unwrap();
        let (h1, _) = a_store.import_bytes(&v1.encode()).unwrap();
        let record = Published {
            id: hex::encode(h1),
            directory: hex::encode(list1),
            count: count1,
            signer: signer.clone(),
            key_name: "k".into(),
            published_at: 1,
            index_id: hex::encode(h0),
            seq: 1,
            prev: Some(hex::encode(h0)),
        };
        fs::write(index::published_file(&a_dir, local_id), serde_json::to_vec(&record).unwrap()).unwrap();
        let a_port = Server::start(a_store.clone()).unwrap();
        let a_engine = SyncEngine::new(a_dir.clone(), a_store, Box::new(|_| {}));
        let a_disc = Arc::new(Discovery::start(&a_port, a_engine.hooks()).unwrap());
        a_engine.attach(Arc::clone(&a_disc));
        assert_eq!(a_engine.wants()[0].seq, 1);

        let b_dir = temp_dir("gossip-b");
        let b_store = files_in(&b_dir);
        index::remember_index(
            &b_dir,
            &ChainInfo { index_id: hex::encode(h0), seq: 0, signer, name: "Photos".into() },
            &hex::encode(h0),
            "Gossip",
        )
        .unwrap();
        let updates: Arc<Mutex<Vec<IndexUpdate>>> = Arc::default();
        let b_engine = SyncEngine::new(
            b_dir.clone(),
            b_store,
            Box::new({
                let updates = Arc::clone(&updates);
                move |u| updates.lock().unwrap().push(u)
            }),
        );
        let b_port = Server::start(files_in(&b_dir)).unwrap();
        let b_disc = Arc::new(Discovery::start(&b_port, b_engine.hooks()).unwrap());
        b_engine.attach(Arc::clone(&b_disc));

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(u) = updates.lock().unwrap().first() {
                assert_eq!(u.seq, 1);
                assert_eq!(u.version, hex::encode(h1));
                assert_eq!(u.name, "Gossip");
                assert_eq!(u.from_peer, a_disc.peer_id());
                break;
            }
            assert!(Instant::now() < deadline, "follower never received the update");
            thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(index::known_index(&b_dir, &hex::encode(h0)).unwrap().unwrap().seq, 1);
        assert!(b_dir.join(FETCHED_DIR).join(format!("{}.sqlite", hex::encode(h1))).is_file());
        assert_eq!(a_engine.wants()[0].seq, 1);
    }

    #[test]
    fn rejects_unfollowed_foreign_and_broken_versions() {
        let key = SigningKey::generate(&mut OsRng);
        let (_server, pub_store, pub_addr, h0, _v0, h1, v1) = publisher("pub2", &key);
        let index_id = hex::encode(h0);

        let dir = temp_dir("follower2");
        let engine = SyncEngine::new(dir.clone(), files_in(&dir), Box::new(|_| {}));

        assert!(engine.pull(&index_id, &hex::encode(h1), pub_addr, "peer").is_err());

        index::remember_index(
            &dir,
            &ChainInfo { index_id: index_id.clone(), seq: 0, signer: "00".repeat(32), name: "Photos".into() },
            &index_id,
            "x",
        )
        .unwrap();
        let err = engine.pull(&index_id, &hex::encode(h1), pub_addr, "peer").unwrap_err();
        assert!(err.contains("invalid"), "{err}");
        assert_eq!(index::known_index(&dir, &index_id).unwrap().unwrap().seq, 0, "nothing recorded");

        index::forget_index(&dir, &index_id).unwrap();
        let signer = hex::encode(key.verifying_key().to_bytes());
        index::remember_index(
            &dir,
            &ChainInfo { index_id: index_id.clone(), seq: 0, signer, name: "Photos".into() },
            &index_id,
            "x",
        )
        .unwrap();
        let mut gap = v1.clone();
        gap.seq = 5;
        let (gap_hash, _) = pub_store.import_bytes(&gap.encode()).unwrap();
        assert_ne!(gap_hash, h1);
        assert!(engine.pull(&index_id, &hex::encode(gap_hash), pub_addr, "peer").is_err());
        assert_eq!(index::known_index(&dir, &index_id).unwrap().unwrap().seq, 0);

        assert!(engine.pull(&index_id, &hex::encode(hash_block(b"nope")), pub_addr, "peer").is_err());
    }
}
