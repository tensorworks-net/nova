use std::{
    fs,
    path::{Path, PathBuf},
};

pub(crate) mod group;
mod packed;
mod storage;
pub(crate) use group::membership;
pub use group::{GroupHealth, PreservationGroup};
pub(crate) use packed::Payload;
pub(crate) use storage::{configure, dataset_dirs, object_dirs, Store};
pub use storage::{PreservationLocation, PreservationUsage};

fn stores(base: &Path) -> Vec<PathBuf> {
    fs::read_dir(base.join("replicas"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|s| s.to_str()).and_then(crate::files::parse_hash).is_some()
                && p.is_dir()
                && !p.is_symlink()
        })
        .collect()
}
fn stored(base: &Path, key: &str) -> Option<Vec<u8>> {
    for dir in object_dirs(base) {
        let p = dir.join(key);
        if p.metadata().is_ok_and(|m| m.len() <= crate::files::MAX_ENCODED as u64 + 8) {
            if let Ok(data) = fs::read(p) {
                return Some(data);
            }
        }
    }
    None
}
pub(crate) fn object(base: &Path, key: &str) -> Option<Vec<u8>> {
    packed::unpack(key, stored(base, key)?)
}
/// A preserved range as it goes to a reader that accepts these codecs.
pub(crate) fn range(base: &Path, root: &Hash, start: u64, len: u64, accepted: u8) -> Option<(u64, Payload)> {
    if !start.is_multiple_of(RANGE_BYTES) || len == 0 || len > RANGE_BYTES {
        return None;
    }
    let file = stored(base, &format!("r{}", protocol::range_key(root, start)))?;
    let (size, codec, payload) = packed::range(&file)?;
    if size <= start || (size - start).min(RANGE_BYTES) != len {
        return None;
    }
    if codec != compression::NONE && compression::accepts(accepted, codec) {
        return Some((size, (codec, payload.to_vec())));
    }
    let proof = compression::unpack(codec, payload.to_vec(), crate::files::MAX_ENCODED).ok()?;
    crate::files::verified(root, size, start, &proof).is_ok().then_some((size, (compression::NONE, proof)))
}
/// A small file that is preserved as its only range.
pub(crate) fn small(base: &Path, root: &Hash) -> Option<Vec<u8>> {
    let object = object(base, &format!("r{}", protocol::range_key(root, 0)))?;
    let (size, proof) = object.split_at_checked(8)?;
    let size = u64::from_be_bytes(size.try_into().unwrap());
    (size <= RANGE_BYTES).then(|| crate::files::verified(root, size, 0, proof).ok())?
}
pub(crate) fn fragment(base: &Path, address: &Hash, start: u64, accepted: u8) -> Option<(u64, Payload)> {
    if !start.is_multiple_of(RANGE_BYTES) || start >= protocol::MAX_BLOCK {
        return None;
    }
    let key = format!("p{}", hex::encode(address));
    for dir in object_dirs(base) {
        let Ok(mut f) = fs::File::open(dir.join(&key)) else { continue };
        let Some((size, (codec, bytes))) = packed::fragment(&mut f, start).ok()? else { continue };
        if compression::accepts(accepted, codec) {
            return Some((size, (codec, bytes)));
        }
        return Some((size, (compression::NONE, compression::unpack(codec, bytes, RANGE_BYTES as usize).ok()?)));
    }
    let pin = crate::pins::lookup(base, address)?;
    Some((pin.size(), (compression::NONE, pin.fragment(base, start)?)))
}
#[cfg(test)]
pub(crate) fn has(base: &Path, key: &str) -> bool {
    object_dirs(base).iter().any(|p| p.join(key).is_file())
}

use crate::{
    compression, distributed,
    files::{parse_hash, FileStore, Hash, RANGE_BYTES},
    index,
    net::{Endpoint, Fetcher, SMALL},
    protocol::{self, err, hash, Config, Item, Link, Node},
    Nova,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

pub(crate) static SERVED: AtomicU64 = AtomicU64::new(0);
pub(crate) static RECEIVED: AtomicU64 = AtomicU64::new(0);
/// Preservation passes, for a profile by index ID.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Passes<K: Ord = String> {
    /// What is being worked on now, and how far each is in percent.
    pub running: BTreeMap<K, u8>,
    /// How many have ended. Some are too short to be seen running.
    pub ended: u64,
}

/// By replica folder.
static PASSES: Mutex<Passes<PathBuf>> = Mutex::new(Passes { running: BTreeMap::new(), ended: 0 });

/// The error of a pass that ended because its contribution is being removed.
pub const STOPPED: &str = "Preservation stopped";

/// Replica folders that are being removed. A pass on one gives way.
static STOPPING: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

struct Stopping(PathBuf);
impl Stopping {
    fn start(dir: &Path) -> Self {
        STOPPING.lock().unwrap().push(dir.to_owned());
        Self(dir.to_owned())
    }
}
impl Drop for Stopping {
    fn drop(&mut self) {
        let mut all = STOPPING.lock().unwrap();
        if let Some(at) = all.iter().position(|dir| *dir == self.0) {
            all.swap_remove(at);
        }
    }
}

/// Lists a pass while it runs.
struct Running(PathBuf);
impl Running {
    fn start(dir: &Path, percent: u8) -> Self {
        let running = Self(dir.to_owned());
        running.set(percent);
        running
    }
    fn set(&self, percent: u8) {
        PASSES.lock().unwrap().running.insert(self.0.clone(), percent);
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        let mut passes = PASSES.lock().unwrap();
        passes.running.remove(&self.0);
        passes.ended += 1;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Policy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<PreservationGroup>,
    pub metadata: bool,
    pub content: bool,
    pub budget: Option<u64>,
    pub prefixes: Vec<String>,
    pub target: u16,
    pub prioritize: bool,
    pub follow: bool,
}
/// Copies kept by a preservation group. Members with different targets do not work together, so all share one default.
pub const GROUP_TARGET: u16 = 4;

impl Default for Policy {
    fn default() -> Self {
        Self {
            group: None,
            metadata: true,
            content: true,
            budget: Some(1_000_000_000),
            prefixes: vec![],
            target: 3,
            prioritize: true,
            follow: true,
        }
    }
}
impl Policy {
    pub fn default_target(grouped: bool) -> u16 {
        if grouped {
            GROUP_TARGET
        } else {
            Self::default().target
        }
    }
    fn roster_reserve(&self) -> u64 {
        // Reserve half of each policy allocation for status.
        let bytes = self.group.as_ref().map_or(0, |g| g.members.len() as u64 * 67);
        rounded(bytes.saturating_sub(4096)) * 2
    }
    pub fn validate(&self) -> Result<(), String> {
        if let Some(group) = &self.group {
            group.validate()?;
            if !self.metadata || !self.content || !self.prefixes.is_empty() {
                return Err("Groups require both metadata and content with no manual partitions".into());
            }
        }
        if !self.metadata && !self.content {
            return Err("Select metadata, content, or both".into());
        }
        if !(1..=1024).contains(&self.target) {
            return Err("Target replicas must be 1–1024".into());
        }
        if self.prefixes.len() > 128 || self.prefixes.iter().any(|p| p.is_empty() || !protocol::valid_prefix(p)) {
            return Err("Use up to 128 lowercase hex prefixes of 1–32 digits".into());
        }
        if self.budget.is_some_and(|n| n < 32768) {
            return Err("Reserve at least 32 KiB for verification and policy data".into());
        }
        Ok(())
    }
    fn matches(&self, key: &str) -> bool {
        self.prefixes.is_empty() || self.prefixes.iter().any(|p| p.starts_with(key) || key.starts_with(p))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Status {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupHealth>,
    pub index_id: String,
    pub version: String,
    pub policy: Policy,
    pub used: u64,
    pub metadata_held: u64,
    pub metadata_total: u64,
    pub chunks_held: u64,
    pub chunks_total: u64,
    pub external_only: u64,
    pub bridged: u64,
    pub observed: u64,
    pub below_target: u64,
    pub no_peer_claims: u64,
    pub failed: u64,
    pub limited: bool,
    pub checked_at: u64,
    pub last_error: Option<String>,
    #[serde(default)]
    pub seed: u64,
    /// How much of what this device set out to hold is stored. A repeat pass starts from the last value.
    #[serde(default)]
    pub percent: u8,
}
impl Status {
    /// The percentage by what was counted. A full allocation is as good as holding everything.
    fn measured(&self) -> u8 {
        if self.checked_at > 0 && self.failed == 0 {
            return 100;
        }
        // A record is about 4 KiB. A chunk is up to 1 MiB, but small files have small ones.
        const CHUNK: f64 = 16.;
        let policy = &self.policy;
        let part: f64 = policy.prefixes.iter().map(|p| 16f64.powi(-(p.len() as i32))).sum();
        let part = if policy.prefixes.is_empty() { 1. } else { part.min(1.) };
        // Members of a group share the chunks.
        let shared = self.group.as_ref().map_or(1., |g| (f64::from(policy.target) / g.members.max(1) as f64).min(1.));
        let (mut held, mut goal) = (0., 0.);
        if policy.metadata {
            held += self.metadata_held as f64;
            goal += self.metadata_total as f64 * part;
        }
        if policy.content {
            held += self.chunks_held as f64 * CHUNK;
            goal += self.chunks_total as f64 * part * shared * CHUNK;
        }
        let items = if goal > 0. { held / goal } else { 0. };
        let space = policy.budget.map_or(0., |n| self.used as f64 / n as f64);
        (items.max(space) * 100.).min(100.) as u8
    }
    /// Where a pass for this version and policy starts.
    fn resumed(&self, version: &str, policy: &Policy, items: u64) -> u8 {
        if self.policy != *policy {
            0
        } else if self.version == version {
            self.percent
        } else {
            // Most of the last version is usually in the next one.
            let last = self.metadata_total + self.chunks_total;
            (u128::from(self.percent) * u128::from(last.min(items)) / u128::from(items.max(1))).min(99) as u8
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Count {
    Snapshot,
    PerIndex,
    Exclusive,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub datasets: Vec<Status>,
    pub used: u64,
    pub limit: Option<u64>,
    pub session_sent: u64,
    pub session_received: u64,
}
fn path(base: &Path, id: &str) -> Result<PathBuf, String> {
    if !parse_hash(id).is_some_and(|h| hex::encode(h) == id) {
        return Err("Use a canonical dataset ID".into());
    }
    Ok(base.join("replicas").join(id))
}
fn load(dir: &Path) -> Result<Status, String> {
    let mut status: Status = serde_json::from_slice(&fs::read(dir.join("policy.json")).map_err(err)?).map_err(err)?;
    let measured = status.measured();
    // An interrupted pass has not counted everything yet.
    status.percent = if status.checked_at == 0 { status.percent.max(measured) } else { measured };
    Ok(status)
}
fn save<T: Serialize>(dst: &Path, value: &T) -> Result<(), String> {
    let mut tmp = tempfile::NamedTempFile::new_in(dst.parent().unwrap()).map_err(err)?;
    serde_json::to_writer(tmp.as_file(), value).map_err(err)?;
    tmp.as_file().sync_all().map_err(err)?;
    let start = std::time::Instant::now();
    loop {
        match tmp.persist(dst) {
            Ok(_) => return Ok(()),
            // Windows does not replace a file while someone reads it, which is over in a moment.
            Err(e)
                if cfg!(windows)
                    && e.error.kind() == std::io::ErrorKind::PermissionDenied
                    && start.elapsed().as_secs() < 2 =>
            {
                tmp = e.file;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => return Err(err(e)),
        }
    }
}
pub(crate) fn follows(base: &Path, id: &str) -> bool {
    path(base, id).ok().is_some_and(|p| !p.join("policy.json").is_file() || load(&p).is_ok_and(|s| s.policy.follow))
}
fn lock(base: &Path) -> Result<fs::File, String> {
    let f = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(base.join("replication.lock"))
        .map_err(err)?;
    f.try_lock().map_err(|_| "Another replication pass is active. Try again when it finishes.".to_owned())?;
    Ok(f)
}
fn limit(base: &Path) -> Result<Option<u64>, String> {
    let p = crate::access::profile(base).join("replication-limit.json");
    if !p.exists() {
        return Ok(None);
    }
    serde_json::from_slice(&fs::read(p).map_err(err)?).map_err(err)
}
fn elsewhere(base: &Path) -> Result<u64, String> {
    let mut total = 0;
    for other in crate::access::bases(base).iter().filter(|b| *b != base) {
        let mut seen = HashSet::new();
        let drives = storage::drives(other)?;
        for dir in stores(other) {
            total += overhead(&dir)?;
            let id = dir.file_name().and_then(|s| s.to_str()).ok_or("Invalid pool")?;
            storage::objects(&drives, id, |_, key, _, size| {
                if seen.insert(key) {
                    total += size;
                }
                Ok(())
            })?;
        }
    }
    Ok(total)
}
fn rounded(n: u64) -> u64 {
    n.div_ceil(4096) * 4096
}
fn allocated(p: &Path) -> Result<u64, String> {
    let m = p.symlink_metadata().map_err(err)?;
    if m.is_symlink() {
        return Err("Symlink in replica pool".into());
    }
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::fs::MetadataExt;
        m.blocks() * 512
    };
    #[cfg(windows)]
    let bytes = {
        use std::os::windows::ffi::OsStrExt;
        let name = p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
        let mut hi = 0;
        let lo = unsafe { windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW(name.as_ptr(), &mut hi) };
        if lo == u32::MAX {
            rounded(m.len())
        } else {
            ((hi as u64) << 32) + lo as u64
        }
    };
    Ok(bytes.max(rounded(m.len())))
}
fn is_object(key: &str) -> bool {
    let suffix = key.strip_prefix(['r', 'p']).unwrap_or(key);
    suffix.len() == 64 && suffix.bytes().all(|v| v.is_ascii_hexdigit())
}
/// Charge the active proof chain even when the subscription is pinned.
fn overhead(dir: &Path) -> Result<u64, String> {
    let base = dir.parent().and_then(Path::parent).ok_or("Bad pool path")?;
    let id = dir.file_name().and_then(|s| s.to_str()).ok_or("Bad dataset ID")?;
    proof_cost(dir, base, index::known_index(base, id)?.as_ref())
}
fn proof_cost(dir: &Path, base: &Path, k: Option<&index::KnownIndex>) -> Result<u64, String> {
    let mut cost = allocated(dir)?.max(4096) + 16384;
    if dir.join("policy.json").metadata().is_ok_and(|m| m.len() > 4096) {
        cost += load(dir)?.policy.roster_reserve();
    }
    let Some(k) = k else { return Ok(cost) };
    let files = FileStore::open(&base.join("files")).map_err(err)?;
    let mut next = parse_hash(&k.version);
    for i in 0..=k.seq.min(100000) {
        let Some(key) = next else { break };
        cost += allocated(&files.path(&key))?;
        let bytes = files.fetch_small(&mut files.clone(), &key).map_err(err)?;
        let m = index::Manifest::decode(&bytes)?;
        if i == 0 {
            let root = m.directory_hash()?;
            let d: protocol::Directory = protocol::decode(&files.fetch_small(&mut files.clone(), &root).map_err(err)?)?;
            for h in [root, hash(&d.schema)?] {
                let p = files.path(&h);
                cost += allocated(&p)?;
                let obao = p.with_extension("obao");
                if obao.exists() {
                    cost += allocated(&obao)?
                }
            }
        }
        next = m.prev_hash()?;
    }
    Ok(cost)
}
struct Stored {
    drive: usize,
    size: u64,
    dataset: usize,
}
struct Pool {
    dir: PathBuf,
    datasets: Vec<PathBuf>,
    current: usize,
    drives: Vec<storage::Drive>,
    others: HashMap<String, Stored>,
    held: HashMap<String, Stored>,
    live: HashSet<String>,
    global_limit: u64,
    budget: u64,
    global: u64,
    used: u64,
    compress: bool,
}
impl Pool {
    fn open(base: &Path, dir: PathBuf, budget: u64) -> Result<Self, String> {
        let mut others = HashMap::new();
        let mut held = HashMap::new();
        let mut used = 0;
        let mut global = 0;
        let mut drives = storage::drives(base)?;
        let mut charged = vec![0; drives.len()];
        let datasets = stores(base);
        let current = datasets.iter().position(|d| d == &dir).ok_or("Missing replica policy folder")?;
        for (dataset, d) in datasets.iter().enumerate() {
            let overhead = overhead(d)?;
            if dataset == current {
                used += overhead
            }
            global += overhead;
            let id = d.file_name().unwrap().to_str().unwrap();
            storage::objects(&drives, id, |drive, key, _, size| {
                if !held.contains_key(&key) && !others.contains_key(&key) {
                    global += size;
                    charged[drive] += size;
                }
                let item = Stored { drive, size, dataset };
                if dataset == current {
                    held.insert(key, item);
                    used += size;
                } else {
                    others.insert(key, item);
                }
                Ok(())
            })?;
        }
        for (d, n) in drives.iter_mut().zip(charged) {
            d.used = n;
        }
        storage::charge_other_scopes(base, &mut drives)?;
        Ok(Self {
            dir,
            datasets,
            current,
            drives,
            others,
            held,
            live: HashSet::new(),
            global_limit: match limit(base)? {
                Some(n) => n.saturating_sub(elsewhere(base)?),
                None => u64::MAX,
            },
            budget,
            global,
            used,
            compress: crate::extensions::load(crate::access::profile(base))?.compression,
        })
    }
    fn object_path(&self, item: &Stored, key: &str) -> PathBuf {
        self.drives[item.drive].root.join(self.datasets[item.dataset].file_name().unwrap()).join(key)
    }
    /// Take in what another pass stored meanwhile, and keep it.
    fn reopen(&mut self, base: &Path) -> Result<(), String> {
        let old = std::mem::replace(self, Self::open(base, self.dir.clone(), self.budget)?);
        self.live = old.live;
        self.live.extend(self.held.keys().filter(|k| !old.held.contains_key(*k)).cloned());
        Ok(())
    }
    fn remove(&mut self, key: &str) -> Result<(), String> {
        if let Some(item) = self.held.remove(key) {
            fs::remove_file(self.object_path(&item, key)).map_err(err)?;
            self.used -= item.size;
            if !self.others.contains_key(key) {
                self.drives[item.drive].used -= item.size;
                self.global -= item.size
            }
        }
        Ok(())
    }
    fn trim(&mut self) -> Result<(), String> {
        let mut keys: Vec<_> = self.held.keys().cloned().collect();
        keys.sort_by_key(|k| (!k.starts_with(['r', 'p']), std::cmp::Reverse(self.held[k].size)));
        for key in keys {
            if self.used <= self.budget && self.global <= self.global_limit {
                break;
            }
            self.remove(&key)?;
        }
        if self.used > self.budget {
            return Err("Allocation cannot fit replica bookkeeping".into());
        }
        Ok(())
    }
    fn holds(&self, item: &Stored, key: &str, data: &[u8]) -> Result<bool, String> {
        let file = fs::read(self.object_path(item, key)).map_err(err)?;
        Ok(packed::unpack(key, file).is_some_and(|held| held == data))
    }
    /// Store an object unless it takes more space than this. Returns the space.
    fn keep(&mut self, key: String, data: &[u8], most: u64) -> Result<Option<u64>, String> {
        if let Some(item) = self.held.get(&key) {
            let size = item.size;
            if size > most {
                return Ok(None);
            }
            if self.holds(item, &key, data)? {
                self.live.insert(key);
                return Ok(Some(size));
            }
            self.remove(&key)?;
        }
        let id = self.dir.file_name().unwrap().to_str().unwrap();
        let free = self.budget.saturating_sub(self.used).min(most);
        let (drive, size) = if let Some(other) = self.others.get(&key) {
            if other.size > free {
                return Ok(None);
            }
            if !self.holds(other, &key, data)? {
                return Err("Damaged shared object".into());
            }
            let dir = self.drives[other.drive].directory(id)?;
            fs::hard_link(self.object_path(other, &key), dir.join(&key)).map_err(err)?;
            (other.drive, other.size)
        } else {
            let packed = packed::pack(&key, data, self.compress);
            let bytes = packed.as_deref().unwrap_or(data);
            let budget = free.min(self.global_limit.saturating_sub(self.global));
            if rounded(bytes.len() as u64) > budget {
                return Ok(None);
            }
            let Some((drive, size)) = storage::place(&mut self.drives, id, &key, bytes, budget, false)? else {
                return Ok(None);
            };
            self.global += size;
            (drive, size)
        };
        self.used += size;
        self.held.insert(key.clone(), Stored { drive, size, dataset: self.current });
        self.live.insert(key);
        Ok(Some(size))
    }
    fn sweep(&mut self) -> Result<(), String> {
        let obsolete: Vec<_> = self.held.keys().filter(|k| !self.live.contains(*k)).cloned().collect();
        for key in obsolete {
            self.remove(&key)?
        }
        Ok(())
    }
}

struct Pass<'a> {
    group: Option<&'a group::Plan>,
    files: &'a FileStore,
    peers: &'a [Endpoint],
    version: Hash,
    config: Config,
    fetch: Fetcher,
    providers: crate::bridges::Providers,
    pool: &'a mut Pool,
    status: &'a mut Status,
    remaining: u64,
    report: &'a mut dyn FnMut(&Status),
    checkpoint: std::time::Instant,
    /// Asked now and then whether other work changed the pool or the group.
    tend: &'a mut dyn FnMut() -> bool,
    tended: std::time::Instant,
}
/// Members look for changes in their group this often, also during a pass.
const PROBE: std::time::Duration = std::time::Duration::from_secs(60);
struct Candidate {
    outside: bool,
    position: u8,
    prefix: String,
    item: Item,
    replicas: usize,
    owners: Vec<Endpoint>,
    key: String,
}
impl Pass<'_> {
    fn order(&self, key: &str) -> u64 {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.status.seed.to_be_bytes());
        hash.update(key.as_bytes());
        u64::from_be_bytes(hash.finalize().as_bytes()[..8].try_into().unwrap())
    }
    fn keep(&mut self, key: String, data: &[u8]) -> Result<bool, String> {
        if self.pool.live.contains(&key) {
            return Ok(true);
        }
        let size = self.pool.keep(key, data, self.remaining)?;
        self.remaining -= size.unwrap_or(0);
        self.status.limited |= size.is_none();
        Ok(size.is_some())
    }
    /// Fails once the contribution is being removed.
    fn proceed(&self) -> Result<(), String> {
        if STOPPING.lock().unwrap().contains(&self.pool.dir) {
            return Err(STOPPED.into());
        }
        Ok(())
    }
    fn interrupted(&mut self) -> bool {
        if self.group.is_none() || self.tended.elapsed() < PROBE {
            return false;
        }
        let changed = (self.tend)();
        self.tended = std::time::Instant::now();
        changed
    }
    /// Read tree nodes from the top of the stack ahead.
    fn expect_nodes(&mut self, first: &Hash, stack: &[(String, Link)]) {
        if !self.fetch.expects(first) {
            let next = stack.iter().rev().take(64).filter_map(|(_, link)| link.hash().ok());
            self.fetch.read_ahead(std::iter::once(*first).chain(next).map(|hash| (hash, 8192)));
        }
    }
    /// Read records and small files ahead that are not here yet.
    fn expect_items<'b>(&mut self, items: impl Iterator<Item = &'b Item>) {
        let small = |item: &Item| match item {
            Item::File { manifest, .. } => Some((hash(manifest).ok()?, 1024)),
            Item::Range { root, size, .. } if *size <= SMALL => Some((hash(root).ok()?, *size)),
            _ => None,
        };
        let missing = items.filter(|item| item.object().is_ok_and(|key| !self.pool.held.contains_key(&key)));
        let next: Vec<_> = missing.filter_map(small).collect();
        self.fetch.read_ahead(next);
    }
    fn failed(&mut self, e: String) {
        self.status.failed += 1;
        self.status.last_error = Some(e.chars().take(200).collect());
    }
    fn rank(&self, work: &mut [Candidate]) {
        work.sort_by_cached_key(|x| {
            let held = x.item.object().is_ok_and(|k| self.pool.held.contains_key(&k));
            let (priority, external) = if self.status.policy.prioritize {
                (
                    x.replicas.min(self.status.policy.target as usize),
                    self.providers.observed(&x.item).unwrap_or_default(),
                )
            } else {
                (0, 0)
            };
            std::cmp::Reverse((!held, priority, x.outside, external, self.order(&x.key)))
        });
    }
    fn minimum(item: &Item) -> u64 {
        match item {
            Item::File { .. } => 4096,
            Item::Block { block, .. } => rounded(block.size),
            Item::Range { size, start, .. } => rounded((size - start).min(RANGE_BYTES) + 8),
        }
    }
    fn pinned(&self, item: &Item) -> Result<bool, String> {
        Ok(match item {
            Item::Block { block, .. } => crate::pins::lookup(self.files.base(), &block.address()?)
                .is_some_and(|pin| pin.verified(self.files.base(), block)),
            Item::File { manifest, .. } => self.files.has(&hash(manifest)?),
            Item::Range { root, size, .. } => self.files.size(&hash(root)?).map_err(err)? == Some(*size),
        })
    }
    fn fits(&self, key: &str, bytes: u64) -> bool {
        let pool = &self.pool;
        (self.group.is_none() || pool.budget.saturating_sub(pool.used) >= bytes)
            && (pool.others.contains_key(key)
                || (pool.global_limit.saturating_sub(pool.global) >= bytes
                    && pool.drives.iter().any(|d| d.free() >= bytes)))
    }
    /// Read an item from this peer, its owners or a bridge, and verify it.
    fn obtain(&mut self, item: &Item, owners: &[Endpoint]) -> Result<Vec<u8>, String> {
        self.fetch.prefer(owners);
        let fetch = &mut self.fetch;
        match item {
            Item::File { manifest, .. } => {
                fetch.block(&hash(manifest)?).and_then(|v| item.check(&v, &self.config).map(|_| v))
            }
            Item::Block { block, .. } if !block.supported() => {
                Err(format!("Unsupported block digest {}", block.algorithm))
            }
            Item::Block { block, hint, hint_size, ordinal } => fetch.verified_block(block).or_else(|_| {
                let bytes =
                    self.providers.fetch(self.files.base(), fetch, &hash(hint)?, *hint_size, *ordinal, block)?;
                if !block.verifies(&bytes) {
                    return Err("Provider returned corrupt data".into());
                }
                Ok(bytes)
            }),
            Item::Range { root, size, start } => fetch.chunk(&hash(root)?, *size, *start).map(|(proof, _)| {
                let mut v = size.to_be_bytes().to_vec();
                v.extend(proof);
                v
            }),
        }
    }
    /// Copy what this member lacks and should hold, without rereading what it has. Items with at most one staying
    /// copy are fetched as they are found, the rest afterward, fewest copies first. True if the group changed.
    fn mend(&mut self, root: Link, content: bool) -> Result<bool, String> {
        let group = self.group.expect("only groups are mended");
        let mut queue = BTreeMap::from([(1, vec![(String::new(), root)])]);
        while let Some((copies, mut stack)) = queue.pop_first() {
            while let Some((p, link)) = stack.pop() {
                self.proceed()?;
                if link.count == 0 {
                    continue;
                }
                let h = link.hash()?;
                self.expect_nodes(&h, &stack);
                let data = match self.fetch.block(&h) {
                    Ok(v) => v,
                    Err(e) => {
                        self.failed(e);
                        continue;
                    }
                };
                let items = match protocol::node(&data, &link, &p, content)? {
                    Node::Branch(mut children) => {
                        if self.files.has(&h) || self.keep(hex::encode(h), &data)? {
                            children.sort_by_key(|c| self.order(&format!("{p}{:x}", c.digit)));
                            stack.extend(children.into_iter().map(|c| (format!("{p}{:x}", c.digit), c.link)));
                        }
                        continue;
                    }
                    Node::Leaf(items) => items,
                };
                let count = items.len();
                let mut lacking = vec![];
                for (i, item) in items.into_iter().enumerate() {
                    let (key, object) = (item.key()?, item.object()?);
                    let wanted = !content || group.may_hold(&key);
                    if wanted && !self.pool.held.contains_key(&object) && !self.pinned(&item)? {
                        lacking.push((i, item, key, object));
                    }
                }
                if lacking.is_empty() || (!self.files.has(&h) && !self.keep(hex::encode(h), &data)?) {
                    continue;
                }
                let mut claims =
                    distributed::group_inventory(&mut self.fetch, group.peers(), &self.version, content, &p, count);
                let mut later = None;
                self.expect_items(lacking.iter().map(|(_, item, ..)| item));
                for (i, item, key, object) in lacking {
                    self.proceed()?;
                    if self.interrupted() {
                        return Ok(true);
                    }
                    let owners = std::mem::take(&mut claims.owners[i]);
                    let mut health = GroupHealth::default();
                    if content && !group.select(&mut self.fetch, &mut health, &item, &key, &owners, false) {
                        continue;
                    }
                    let staying = group.staying(&owners);
                    if staying > copies {
                        later = Some(later.map_or(staying, |n: usize| n.min(staying)));
                        continue;
                    }
                    if !self.fits(&object, Self::minimum(&item)) {
                        self.status.limited = true;
                        continue;
                    }
                    match self.obtain(&item, &owners) {
                        Ok(data) if self.keep(object, &data)? => {
                            *(if content { &mut self.status.chunks_held } else { &mut self.status.metadata_held }) += 1;
                            self.status.used = self.pool.used;
                            (self.report)(self.status);
                        }
                        Ok(_) => {}
                        Err(e) => self.failed(e),
                    }
                }
                if let Some(copies) = later {
                    queue.entry(copies).or_default().push((p, link));
                }
            }
        }
        Ok(false)
    }
    fn tree(&mut self, link: Link, content: bool) -> Result<(), String> {
        if link.count == 0 {
            return Ok(());
        }
        let plan = distributed::Planner {
            files: self.files,
            peers: self.peers,
            version: self.version,
            seed: self.status.seed,
            content,
        };
        let unit = if content { RANGE_BYTES + 4096 } else { 4096 };
        let groups = link.count / (self.remaining / unit).max(1);
        let depth = (1u8..=6).rev().find(|d| groups >= 16u64.pow(*d as u32));
        let preferred = if self.group.is_none()
            && self.status.policy.prioritize
            && self.status.policy.prefixes.is_empty()
            && link.count > 1024
        {
            depth.and_then(|d| plan.assignment(&mut self.fetch, d))
        } else {
            None
        };
        let mut stack = vec![(String::new(), link)];
        let mut examined = 0;
        let cap = if self.group.is_none() && self.status.policy.budget.is_some() {
            (self.remaining / 4096).saturating_mul(2).clamp(64, 1_000_000)
        } else {
            u64::MAX
        };
        while !stack.is_empty() {
            if self.remaining < 4096 || examined >= cap {
                self.status.limited = true;
                break;
            }
            let mut work = vec![];
            let mut paths = HashMap::new();
            while work.len() < 1024 && paths.len() < 32 && examined < cap {
                let Some((p, link)) = stack.pop() else { break };
                self.proceed()?;
                let h = link.hash()?;
                examined += 1;
                self.expect_nodes(&h, &stack);
                let data = match self.fetch.block(&h) {
                    Ok(v) => v,
                    Err(e) => {
                        self.failed(e);
                        continue;
                    }
                };
                match protocol::node(&data, &link, &p, content)? {
                    Node::Branch(mut children) => {
                        if !self.files.has(&h) && !self.keep(hex::encode(h), &data)? {
                            continue;
                        }
                        children.sort_by_key(|c| {
                            let path = format!("{p}{:x}", c.digit);
                            (preferred.as_ref().is_some_and(|k| k.starts_with(&path)), self.order(&path))
                        });
                        for c in children {
                            let next = format!("{p}{:x}", c.digit);
                            if self.status.policy.matches(&next) {
                                stack.push((next, c.link))
                            }
                        }
                    }
                    Node::Leaf(items) => {
                        let mut claims = match self.group {
                            Some(group) => distributed::group_inventory(
                                &mut self.fetch,
                                group.peers(),
                                &self.version,
                                content,
                                &p,
                                items.len(),
                            ),
                            None => plan.inventory(&mut self.fetch, &p, items.len()),
                        };
                        paths.insert(p.clone(), (h, data, claims.coordinator, Vec::new()));
                        for (i, item) in items.into_iter().enumerate() {
                            let key = item.key()?;
                            if !self.status.policy.matches(&key) {
                                continue;
                            }
                            let owners = std::mem::take(&mut claims.owners[i]);
                            let replicas = self.group.map_or_else(|| claims.copies[i] as usize, |g| g.staying(&owners));
                            self.status.observed += 1;
                            if owners.is_empty() {
                                self.status.no_peer_claims += 1
                            }
                            if replicas < self.status.policy.target as usize {
                                self.status.below_target += 1
                            }
                            if let Some(group) = self.group {
                                group.observe(self.status, &owners);
                                if content {
                                    let object = item.object()?;
                                    let held = self.pool.held.contains_key(&object);
                                    if !group.select(
                                        &mut self.fetch,
                                        self.status.group.as_mut().unwrap(),
                                        &item,
                                        &key,
                                        &owners,
                                        held,
                                    ) {
                                        if held {
                                            self.pool.remove(&object)?;
                                        }
                                        continue;
                                    }
                                }
                            }
                            work.push(Candidate {
                                outside: preferred.as_ref().is_some_and(|p| !key.starts_with(p)),
                                position: i as u8,
                                prefix: p.clone(),
                                item,
                                replicas,
                                owners,
                                key,
                            });
                        }
                    }
                }
            }
            self.rank(&mut work);
            self.expect_items(work.iter().rev().map(|x| &x.item));
            let mut reranked = HashSet::new();
            let mut any_fit = false;
            let mut seeds = Vec::new();
            while let Some(x) = work.pop() {
                self.proceed()?;
                if self.interrupted() {
                    self.pool.reopen(self.files.base())?;
                }
                let (h, path, ..) = &paths[&x.prefix];
                let key = x.item.object()?;
                let overhead = if self.files.has(h) || self.pool.live.contains(&hex::encode(h)) {
                    0
                } else {
                    rounded(path.len() as u64)
                };
                let minimum = Self::minimum(&x.item);
                let pinned = self.pinned(&x.item)?;
                if !pinned && !self.pool.live.contains(&key) && self.remaining < minimum + overhead {
                    self.status.limited = true;
                    continue;
                }
                if !pinned && !self.pool.held.contains_key(&key) && !self.fits(&key, minimum) {
                    self.status.limited = true;
                    continue;
                }
                any_fit = true;
                if overhead > 0 && !self.keep(hex::encode(h), path)? {
                    continue;
                }
                if !self.pool.live.contains(&key) && !(pinned && matches!(x.item, Item::Block { .. })) {
                    let result = self.obtain(&x.item, &x.owners);
                    if let Item::Block { hint, .. } = &x.item {
                        if self.status.policy.prioritize
                            && self.providers.observed(&x.item).is_some()
                            && reranked.len() < 8
                            && reranked.insert(hint.clone())
                        {
                            self.rank(&mut work);
                        }
                    }
                    let data = match result {
                        Ok(v) => v,
                        Err(e) => {
                            self.failed(e);
                            continue;
                        }
                    };
                    if !pinned && !self.keep(key, &data)? {
                        continue;
                    }
                }
                if !pinned {
                    match &x.item {
                        Item::Range { root, size, .. } => seeds.push((hash(root)?, *size)),
                        Item::Block { block, .. } => seeds.push((block.address()?, block.size)),
                        Item::File { .. } => (),
                    }
                    paths.get_mut(&x.prefix).unwrap().3.push(x.position);
                }
                if let Some(group) = self.group {
                    group.stored(self.status, &x.owners);
                }
                if content {
                    self.status.chunks_held += 1
                } else {
                    self.status.metadata_held += 1
                }
                self.status.used = self.pool.used;
                self.status.percent = self.status.percent.max(self.status.measured());
                (self.report)(self.status);
                if self.checkpoint.elapsed().as_secs() >= 2 {
                    save(&self.pool.dir.join("policy.json"), self.status)?;
                    self.checkpoint = std::time::Instant::now();
                }
            }
            crate::seeding::remember(self.files.base(), seeds)?;
            for (p, (_, _, coordinator, mut saved)) in paths {
                if let Some(peer) = coordinator {
                    if !saved.is_empty() {
                        saved.sort_unstable();
                        plan.confirm(&mut self.fetch, peer, p, saved);
                    }
                }
            }
            if self.group.is_none() && !any_fit && self.status.limited && examined >= 64 {
                break;
            }
        }
        Ok(())
    }
}

/// The stores of a profile, and the layout each group last mended for.
struct Upkeep<'a> {
    stores: Vec<FileStore>,
    peers: &'a dyn Fn() -> Vec<Endpoint>,
    mended: &'a RefCell<HashMap<PathBuf, Hash>>,
}
impl Upkeep<'_> {
    /// Mend every group whose members changed. True if anything may have been stored.
    fn tend(&self) -> bool {
        let mut changed = false;
        for files in &self.stores {
            for dir in stores(files.base()) {
                changed |= self.tend_store(files, &dir).unwrap_or(false);
            }
        }
        changed
    }
    fn tend_store(&self, files: &FileStore, dir: &Path) -> Result<bool, String> {
        let base = files.base();
        let mut status = load(dir)?;
        let policy = status.policy.clone();
        let Some(group) = &policy.group else { return Ok(false) };
        let k = index::known_index(base, &status.index_id)?.ok_or("Unfollowed")?;
        let version = parse_hash(&k.version).ok_or("Bad version")?;
        let discover = || {
            let leaving = group::leaving(dir);
            group::Plan::discover(files, &(self.peers)(), &version, group, policy.target, leaving, None)
        };
        let plan = discover()?;
        if self.mended.borrow().get(dir) == Some(&plan.fingerprint) {
            return Ok(false);
        }
        let mut pool = Pool::open(base, dir.to_owned(), policy.budget.unwrap_or(u64::MAX))?;
        self.mend(files, &k.version, &mut pool, &mut status, plan, &discover, &mut |_| {})?;
        Ok(true)
    }
    /// Copy missing items until none are left for the members present, and return the last layout.
    #[allow(clippy::too_many_arguments)]
    fn mend(
        &self,
        files: &FileStore,
        version: &str,
        pool: &mut Pool,
        status: &mut Status,
        mut plan: group::Plan,
        discover: &dyn Fn() -> Result<group::Plan, String>,
        report: &mut dyn FnMut(&Status),
    ) -> Result<group::Plan, String> {
        let (directory, config) = protocol::catalog(files, version)?;
        let version = parse_hash(version).ok_or("Bad version")?;
        loop {
            let peers = (self.peers)();
            let mut next = None;
            (status.metadata_held, status.chunks_held) = (0, 0);
            let again = {
                let mut pass = Pass {
                    group: Some(&plan),
                    files,
                    peers: &peers,
                    version,
                    fetch: Fetcher::planned(files.clone(), files.routes.order(version, false, "", None, &peers))
                        .routed(version),
                    providers: Default::default(),
                    pool,
                    status,
                    config: config.clone(),
                    remaining: u64::MAX,
                    report,
                    checkpoint: std::time::Instant::now(),
                    tend: &mut || {
                        next = discover().ok().filter(|p| p.fingerprint != plan.fingerprint);
                        next.is_some()
                    },
                    tended: std::time::Instant::now(),
                };
                pass.mend(directory.metadata.clone(), false)? || pass.mend(directory.content.clone(), true)?
            };
            match next {
                Some(p) if again => plan = p,
                _ => break,
            }
        }
        self.mended.borrow_mut().insert(pool.dir.clone(), plan.fingerprint);
        Ok(plan)
    }
}

fn apply(
    base: &Path,
    files: &FileStore,
    upkeep: &Upkeep,
    id: &str,
    policy: Policy,
    probe_only_if_unchanged: bool,
    report: &mut dyn FnMut(&Status),
) -> Result<Status, String> {
    policy.validate()?;
    let dir = path(base, id)?;
    let k = index::known_index(base, id)?.ok_or("Follow a signed version first with fetch --light")?;
    let (directory, config) = protocol::catalog(files, &k.version)?;
    let version = parse_hash(&k.version).ok_or("Bad version")?;
    let prev = load(&dir).ok();
    let peers = &(upkeep.peers)();
    let discover = |g: &PreservationGroup, target| {
        group::Plan::discover(files, &(upkeep.peers)(), &version, g, target, group::leaving(&dir), prev.as_ref())
    };
    let mut group = policy.group.as_ref().map(|g| discover(g, policy.target)).transpose()?;
    if probe_only_if_unchanged {
        if let (Some(plan), Some(old)) = (&group, &prev) {
            let now = plan.health();
            if old.version == k.version
                && old.group.as_ref().is_some_and(|g| {
                    g.plan == now.plan
                        && g.matching_peers == now.matching_peers
                        && g.constrained_peers == now.constrained_peers
                        && (g.retained_chunks == 0
                            || !plan.closed
                            || now.domains < policy.target as usize
                            || now.matching_peers < policy.target as usize)
                })
            {
                return Ok(old.clone());
            }
        }
    }
    fs::create_dir_all(&dir).map_err(err)?;
    if dir.is_symlink() {
        return Err("Invalid replica pool".into());
    }
    let mut pool = Pool::open(base, dir.clone(), policy.budget.unwrap_or(u64::MAX))?;
    let prior = prev.as_ref().map_or(0, |s| s.policy.roster_reserve());
    pool.used = pool.used - prior + policy.roster_reserve();
    pool.global = pool.global - prior + policy.roster_reserve();
    let fixed = pool.used - pool.held.values().map(|v| v.size).sum::<u64>();
    if pool.global_limit < pool.global.saturating_sub(pool.used) + fixed || pool.budget < fixed {
        if prev.is_none() {
            let _ = fs::remove_dir(&dir);
        }
        return Err("Storage limit cannot fit the policy and signed proof chain".into());
    }
    if group.is_some() && pool.used > pool.budget {
        return Err(
            "Group storage already exceeds this budget. Free space or increase the allocation before syncing.".into()
        );
    }
    if group.is_none() {
        pool.trim()?;
    }
    let mut status = Status {
        group: group.as_ref().map(group::Plan::health),
        index_id: id.into(),
        version: k.version,
        policy,
        seed: prev
            .as_ref()
            .filter(|s| s.metadata_held + s.chunks_held > 0)
            .map(|p| p.seed)
            .unwrap_or_else(rand::random),
        metadata_total: directory.metadata.count,
        chunks_total: directory.content.count,
        external_only: directory.external_only,
        bridged: directory.bridged,
        ..Default::default()
    };
    let items = status.metadata_total + status.chunks_total;
    status.percent = prev.as_ref().map_or(0, |s| s.resumed(&status.version, &status.policy, items));
    let running = Running::start(&dir, status.percent);
    let report = &mut |status: &Status| {
        running.set(status.percent);
        report(status);
    };
    let policy_path = dir.join("policy.json");
    save(&policy_path, &status)?;
    let mut fresh = HashSet::new();
    if let (Some(plan), Some(g)) = (group.take(), status.policy.group.clone()) {
        let (target, mut scratch) = (status.policy.target, status.clone());
        let discover = || discover(&g, target);
        group = Some(upkeep.mend(files, &status.version, &mut pool, &mut scratch, plan, &discover, report)?);
        // Verified on arrival
        fresh = std::mem::take(&mut pool.live);
    }
    for _ in 0..2 {
        let count = pool.held.len();
        let overhead = pool.used - pool.held.values().map(|v| v.size).sum::<u64>();
        let shared =
            pool.others.iter().filter(|(k, _)| !pool.held.contains_key(*k)).map(|(_, item)| item.size).sum::<u64>();
        let free = pool.drives.iter().map(storage::Drive::free).fold(0u64, u64::saturating_add);
        let mut remaining = pool.budget.saturating_sub(overhead).min(
            free.min(pool.global_limit.saturating_sub(pool.global))
                .saturating_add(pool.used - overhead)
                .saturating_add(shared),
        );
        if group.is_some() {
            // Group audits must visit every leaf even at capacity.
            remaining = u64::MAX;
            status.group = group.as_ref().map(group::Plan::health);
        }
        pool.live = std::mem::take(&mut fresh);
        status.metadata_held = 0;
        status.chunks_held = 0;
        status.observed = 0;
        status.no_peer_claims = 0;
        status.below_target = 0;
        status.limited = false;
        let mut pass = Pass {
            group: group.as_ref(),
            files,
            peers,
            version,
            fetch: Fetcher::planned(files.clone(), files.routes.order(version, false, "", None, peers)).routed(version),
            providers: Default::default(),
            pool: &mut pool,
            status: &mut status,
            config: config.clone(),
            remaining,
            report,
            checkpoint: std::time::Instant::now(),
            tend: &mut || upkeep.tend(),
            tended: std::time::Instant::now(),
        };
        if pass.status.policy.metadata {
            let both = group.is_none()
                && pass.status.policy.content
                && pass.status.policy.budget.is_some()
                && directory.content.count > 0;
            if both {
                pass.remaining = remaining / 4
            }
            let before = pass.remaining;
            pass.tree(directory.metadata.clone(), false)?;
            remaining -= before - pass.remaining;
        }
        if pass.status.policy.content {
            pass.remaining = remaining;
            pass.tree(directory.content.clone(), true)?;
        }
        let before = pool.held.len();
        if status.failed == 0 && (group.is_none() || !status.limited) {
            pool.sweep()?
        }
        if group.is_some() || count == 0 || pool.held.len() == before || !status.limited {
            break;
        }
    }
    let mut actual = Pool::open(base, dir.clone(), pool.budget)?;
    let before = actual.held.len();
    if group.is_none() {
        actual.trim()?;
    }
    if actual.held.len() != before || actual.used > actual.budget || actual.global > actual.global_limit {
        status.limited = true;
        status.metadata_held = 0;
        status.chunks_held = 0;
        status.last_error = Some("Rechecking after filesystem allocation changes".into())
    }
    status.used = actual.used;
    if let Some(health) = &mut status.group {
        health.unchecked = (status.metadata_total + status.chunks_total).saturating_sub(status.observed);
    }
    status.checked_at = index::now_secs();
    status.percent = status.measured();
    save(&policy_path, &status)?;
    Ok(status)
}

impl Nova {
    pub fn replicate(&self, id: &str, policy: Policy) -> Result<Status, String> {
        self.replicate_with_progress(id, policy, |_| {})
    }
    pub fn replicate_with_progress(
        &self,
        id: &str,
        policy: Policy,
        mut report: impl FnMut(&Status),
    ) -> Result<Status, String> {
        let node = self.of(id);
        if let Some(location) = self.initial_preservation()? {
            self.set_preservation_locations(&[location])?;
        }
        let _lock = lock(&self.profile)?;
        let (peers, mended) = (|| self.addresses(), Default::default());
        let upkeep =
            Upkeep { stores: self.scopes().into_iter().map(|n| n.files).collect(), peers: &peers, mended: &mended };
        apply(&node.dir, &node.files, &upkeep, id, policy, false, &mut report)
    }
    /// Announce that this peer will leave its preservation group, or take that back. The other members copy what it
    /// holds while it can still serve it. It is done when its status shows no retained chunks after a clean pass.
    pub fn leave_group(&self, id: &str, leaving: bool) -> Result<(), String> {
        let node = self.scopes().into_iter().find(|n| path(&n.dir, id).is_ok_and(|p| p.is_dir()));
        let dir = path(&node.as_ref().unwrap_or(self).dir, id)?;
        let group = load(&dir).map_err(|_| "No contribution for this dataset")?.policy.group;
        if group.ok_or("This contribution is not part of a preservation group")?.members.is_empty() {
            return Err("Leaving safely needs a group with a list of allowed peers".into());
        }
        let notice = dir.join(group::LEAVING);
        if leaving {
            fs::write(notice, []).map_err(err)
        } else if notice.exists() {
            fs::remove_file(notice).map_err(err)
        } else {
            Ok(())
        }
    }
    /// The preservation passes of this profile, also those in the background.
    pub fn preserving(&self) -> Passes {
        let passes = PASSES.lock().unwrap();
        let own = passes.running.iter().filter(|(dir, _)| dir.starts_with(&self.profile));
        let running = own.filter_map(|(dir, percent)| Some((dir.file_name()?.to_str()?.to_owned(), *percent)));
        Passes { running: running.collect(), ended: passes.ended }
    }
    pub fn replication_snapshot(&self) -> Result<Report, String> {
        self.report(Count::Snapshot)
    }
    pub fn replication_status(&self) -> Result<Report, String> {
        self.report(Count::PerIndex)
    }
    /// Total physical usage and each index's exclusive share. The difference is
    /// shared data or storage without a current policy. Count each object once per drive.
    pub fn preservation_breakdown(&self) -> Result<Report, String> {
        self.report(Count::Exclusive)
    }
    fn report(&self, count: Count) -> Result<Report, String> {
        let mut all = Report {
            datasets: vec![],
            used: 0,
            limit: limit(&self.profile)?,
            session_sent: SERVED.load(Ordering::Relaxed),
            session_received: RECEIVED.load(Ordering::Relaxed),
        };
        for node in self.scopes() {
            let (datasets, used) = node.report_store(count)?;
            all.datasets.extend(datasets);
            all.used += used;
        }
        all.datasets.sort_by(|a, b| a.index_id.cmp(&b.index_id));
        Ok(all)
    }
    fn report_store(&self, count: Count) -> Result<(Vec<Status>, u64), String> {
        let mut datasets = vec![];
        let mut used = 0;
        let known = index::known_indexes(&self.dir)?;
        let known: HashMap<_, _> = known.iter().map(|k| (k.index_id.as_str(), k)).collect();
        let recount = count != Count::Snapshot;
        let drives = if recount { storage::drives(&self.dir)? } else { vec![] };
        let mut seen = HashMap::new();
        let mut exclusive = Vec::<u64>::new();
        for dir in stores(&self.dir) {
            let id = dir.file_name().and_then(|s| s.to_str()).ok_or("Invalid pool")?;
            let managed = dir.join("policy.json").is_file();
            let head = known.get(id).copied();
            let mut local = 0;
            if recount {
                local = proof_cost(&dir, &self.dir, head)?;
                used += local;
                let current = exclusive.len();
                if managed {
                    exclusive.push(local);
                }
                storage::objects(&drives, id, |drive, key, _, size| {
                    use std::collections::hash_map::Entry;
                    local += size;
                    match seen.entry((drive, key)) {
                        Entry::Vacant(slot) => {
                            used += size;
                            if managed {
                                exclusive[current] += size;
                            }
                            slot.insert(managed.then_some((current, size)));
                        }
                        Entry::Occupied(mut slot) => {
                            // The second owner moves the object to the shared segment.
                            if let Some((first, charged)) = slot.get_mut().take() {
                                exclusive[first] -= charged;
                            }
                        }
                    }
                    Ok(())
                })?;
            }
            if !managed {
                continue;
            }
            let mut s = load(&dir)?;
            if recount {
                s.used = local;
            } else {
                used += s.used
            }
            if !head.is_some_and(|k| k.version == s.version) {
                s.last_error = Some("Contribution is for an earlier or unfollowed version".into());
                s.checked_at = 0;
            }
            datasets.push(s)
        }
        if count == Count::Exclusive {
            for (dataset, bytes) in datasets.iter_mut().zip(exclusive) {
                dataset.used = bytes;
            }
        }
        Ok((datasets, used))
    }
    /// Stop preserving an index and release its storage. A pass of this process on it ends early.
    pub fn remove_replication(&self, id: &str) -> Result<(), String> {
        let node = self.scopes().into_iter().find(|n| path(&n.dir, id).is_ok_and(|p| p.is_dir()));
        let base = &node.as_ref().unwrap_or(self).dir;
        let dir = path(base, id)?;
        let _stopping = Stopping::start(&dir);
        let own = || PASSES.lock().unwrap().running.contains_key(&dir);
        // It gives way after the item it is fetching.
        let patience = std::time::Instant::now();
        let _lock = loop {
            match lock(&self.profile) {
                Err(_) if patience.elapsed().as_secs() < if own() { 60 } else { 5 } => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                lock => break lock?,
            }
        };
        if !dir.is_dir() || dir.is_symlink() {
            return Err("No contribution for this dataset".into());
        }
        let drives = storage::drives(base)?;
        storage::objects(&drives, id, |_, _, path, _| fs::remove_file(path).map_err(err))?;
        for name in ["policy.json", group::LEAVING] {
            let file = dir.join(name);
            if file.try_exists().map_err(err)? {
                fs::remove_file(file).map_err(err)?;
            }
        }
        for d in drives {
            let _ = fs::remove_dir(d.root.join(id));
        }
        let _ = fs::remove_dir(dir);
        Ok(())
    }
    pub fn replication_limit(&self, n: Option<u64>) -> Result<(), String> {
        let _lock = lock(&self.profile)?;
        let settings = self.profile.join("replication-limit.json");
        let Some(cap) = n else { return save(&settings, &n) };
        // Only group handoff can release protected copies.
        let mut protected = 0;
        let mut ordinary = vec![];
        for base in crate::access::bases(&self.profile) {
            let drives = storage::drives(&base)?;
            let mut seen = HashSet::new();
            for dir in stores(&base) {
                protected += overhead(&dir)?;
                if !dir.join("policy.json").exists() || load(&dir)?.policy.group.is_none() {
                    ordinary.push((base.clone(), dir));
                    continue;
                }
                let id = dir.file_name().unwrap().to_str().unwrap();
                storage::objects(&drives, id, |drive, key, _, size| {
                    if seen.insert((drive, key)) {
                        protected += size;
                    }
                    Ok(())
                })?;
            }
        }
        if cap < protected {
            return Err("Limit cannot fit existing group copies and preservation settings. Increase it or remove a contribution first.".into());
        }
        save(&settings, &n)?;
        for (base, d) in ordinary {
            let mut pool = Pool::open(&base, d.clone(), u64::MAX)?;
            if pool.global <= pool.global_limit {
                break;
            }
            pool.trim()?;
            if !d.join("policy.json").exists() {
                continue;
            }
            let mut s = load(&d)?;
            s.limited = true;
            s.metadata_held = 0;
            s.chunks_held = 0;
            s.checked_at = 0;
            s.percent = 0;
            save(&d.join("policy.json"), &s)?;
        }
        Ok(())
    }
}

pub(crate) fn maintain(
    public: FileStore,
    discovery: std::sync::Weak<crate::discovery::Discovery>,
    stop: crate::DownloadCancel,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut delay = 6;
        let mut tick = 0;
        let mended = Default::default();
        let peers = || discovery.upgrade().map(|d| d.block_addrs()).unwrap_or_default();
        loop {
            std::thread::park_timeout(std::time::Duration::from_secs(delay));
            if stop.is_cancelled() || discovery.strong_count() == 0 {
                break;
            }
            delay = 15;
            let probe_groups = tick == 0;
            tick = (tick + 1) % 4;
            let realms = public.realms.as_ref().map(|r| r.list()).unwrap_or_default();
            let all: Vec<_> = std::iter::once(public.clone()).chain(realms).collect();
            let upkeep = Upkeep { stores: all.clone(), peers: &peers, mended: &mended };
            for files in all {
                let base = files.base().to_owned();
                for dir in stores(&base) {
                    if stop.is_cancelled() {
                        return;
                    }
                    let Ok(_lock) = lock(crate::access::profile(&base)) else { break };
                    let Ok(mut status) = load(&dir) else { continue };
                    let Ok(Some(k)) = index::known_index(&base, &status.index_id) else { continue };
                    let recent = status.checked_at > 0
                        && k.version == status.version
                        && index::now_secs().saturating_sub(status.checked_at)
                            < if status.failed > 0 { 30 } else { 300 };
                    if recent && !(probe_groups && status.policy.group.is_some()) {
                        continue;
                    }
                    if let Err(e) =
                        apply(&base, &files, &upkeep, &status.index_id, status.policy.clone(), recent, &mut |_| {})
                    {
                        if stop.is_cancelled() {
                            return;
                        }
                        status.last_error = Some(e);
                        status.failed += 1;
                        status.checked_at = index::now_secs();
                        let _ = save(&dir.join("policy.json"), &status);
                    }
                }
            }
        }
    })
}

pub(crate) fn drain(node: &Nova, worker: &std::thread::JoinHandle<()>) {
    let _guards: Vec<_> = node.scopes().iter().flat_map(|n| stores(&n.dir)).map(|dir| Stopping::start(&dir)).collect();
    worker.thread().unpark();
    while !worker.is_finished() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_status_is_saved_while_others_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.json");
        super::save(&file, &0).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::fs::read(&file);
                    }
                });
            }
            let saved: Result<Vec<_>, _> = (0..100).map(|n| super::save(&file, &n)).collect();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            saved.unwrap();
        });
        assert_eq!(std::fs::read(&file).unwrap(), b"99");
    }
}
