//! Blocking API shared by the desktop and command line.
mod authority;
pub use authority::{PublishingPolicy, Quorum};
mod access;
mod backup;
mod bencode;
mod blocks;
mod bridges;
mod compression;
mod connection;
pub use connection::{ConnectionSettings, ProxyPassword, ProxyType};
mod contents;
mod database;
mod discovery;
mod distributed;
mod drive;
mod entry;
mod exact;
mod extensions;
mod fields;
mod files;
mod folder;
mod fork;
mod hello;
mod history;
mod identity;
mod index;
mod keys;
mod keystore;
mod lanes;
mod listing;
mod media;
mod merkle;
mod mirrors;
#[doc(hidden)]
pub mod model;
mod moving;
mod nested;
mod net;
mod pins;
mod profile;
pub mod protocol;
pub mod query;
mod queue;
pub use queue::Queued;
pub mod replication;
mod search;
mod seeding;
pub use seeding::SeedingLimits;
pub mod live;
mod router;
pub mod semantic;
mod sync;
mod throttle;
mod torrent;
mod traffic;
pub use traffic::PeerScope;
mod transfers;
mod url;
mod usenet;

pub use access::{IndexAccess, IndexKeys, Secret};
pub use backup::{ImportedKeys, KeyBackup, KeyKind, StoredKey};
pub use blocks::{BlockGroup, BlockMap};
pub use contents::{Contents, MAX_READ};
pub use discovery::{DiscoveryConfig, Peer, PeerEstimate};
pub use distributed::{Coverage, Mode as SearchMode};
pub use drive::drive_size;
pub use extensions::{DownloadLocation, ExtensionState, OptionState, PeerAssistance, BITTORRENT, FORWARD, USENET};
pub use fields::SearchField;
pub use folder::{covers, Added, FolderFile};
pub use hello::NAME as CONFIRMATION;
pub use history::{Change, ChangeKind, Changes, Diff, ResolvedEntry, Version};
pub use identity::PeerIdentity;
pub use index::{FileEntry, Folder, KnownIndex, ListedIndex, Published};
pub use keys::{KeyInfo, KeyLock, Protection};
#[doc(hidden)]
pub use keystore::activate_for_tests;
pub use keystore::create_service_key;
pub use listing::{starts_at_once, Listing};
pub use media::type_of_name;
pub use profile::{data_dir, APP_ID};
pub use search::{Hit, SearchPage};
pub use sync::IndexUpdate;
pub use throttle::{Bandwidth, MIN_BANDWIDTH};
pub use torrent::{
    activity::TorrentStatus,
    magnet::{Magnet, Torrent},
    options::{PeerProtocol, SeedAction, TorrentSettings},
    seeder::Seeding,
    seeding::{Seeded, TORRENT_PORTS},
};
pub use transfers::{
    DownloadCancel, FolderProgress, FolderTransfer, Past, PastFolder, Progress, Transfer, TransferChange,
    TransferTarget, Turn, DOWNLOAD_CANCELLED, WAITING,
};
pub use url::{parse_url, parse_version_url, url, version_url};

pub const MAX_SEARCH_OFFSET: usize = 100_000;

pub fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

use discovery::Discovery;
use files::{parse_hash, FileStore};
use index::{Manifest, NewFile};
use net::{Endpoint, Fetcher, Server};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use sync::SyncSet;
use torrent::Bridge;

struct Network {
    discovery: Arc<Discovery>,
    _engine: Arc<SyncSet>,
    _server: Server,
    stop: DownloadCancel,
    replication: std::thread::JoinHandle<()>,
    seeding: OnceLock<std::thread::JoinHandle<()>>,
    seeding_retry: Arc<std::sync::atomic::AtomicBool>,
}

pub struct Nova {
    dir: PathBuf,
    profile: PathBuf,
    files: FileStore,
    public: FileStore,
    network: Option<Arc<Network>>,
    direct: Vec<std::net::SocketAddr>,
    bridge: Arc<Bridge>,
    seen: Arc<Mutex<contents::Peers>>,
    runtime: Arc<OnceLock<tokio::runtime::Runtime>>,
}

#[derive(Clone, Serialize, PartialEq)]
pub struct IndexSummary {
    pub id: String,
    pub name: String,
    pub path: String,
    pub created_at: u64,
    pub file_count: u64,
    pub last_added_at: u64,
    pub published: Option<Published>,
    pub peered: bool,
    pub encrypted: bool,
}

#[derive(Serialize)]
pub struct RemoteIndex {
    pub id: String,
    pub index_id: String,
    pub seq: u64,
    pub name: String,
    pub signer: String,
    pub directory: String,
    pub file_count: u64,
    pub files: Vec<FileEntry>,
}

enum SignerPolicy<'a> {
    /// Follow the requested hash without trusting the signer for unrelated indexes.
    IndexOnly,
    /// Require a trusted or explicitly approved publisher.
    Publisher(Option<&'a str>),
}

impl FetchOutcome {
    fn into_index(self) -> Result<RemoteIndex, String> {
        match self {
            Self::Done { index } => Ok(index),
            Self::NeedsTrust { .. } => Err("Unexpected request for publisher approval".into()),
        }
    }
}

/// Check the format of an index ID, Nova link or invite without opening a profile.
pub fn validate_invite(text: &str) -> Result<(), String> {
    access::Invite::parse(text).map(drop)
}

const FILE_LIST_LIMIT: usize = 10;

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FetchOutcome {
    NeedsTrust { id: String, signer: String },
    Done { index: RemoteIndex },
}

// Serialize profile updates across processes.
fn write_lock(dir: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("catalog.lock"))
        .map_err(|e| e.to_string())?;
    file.lock().map_err(|e| e.to_string())?;
    Ok(file)
}

impl Nova {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        keystore::check_profile(&dir)?;
        Self::open_profile(dir)
    }

    /// Open an isolated service profile without consulting the login keychain.
    pub fn open_with_master_key(dir: PathBuf, path: &Path) -> Result<Self, String> {
        keystore::service(&dir, path)?;
        Self::open_profile(dir)
    }

    fn open_profile(dir: PathBuf) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        profile::allow_files();
        let files = FileStore::open(&dir.join("files")).map_err(|e| e.to_string())?;
        Ok(Self {
            bridge: Arc::new(Bridge::new(&dir)),
            seen: Arc::default(),
            profile: dir.clone(),
            dir,
            public: files.clone(),
            files,
            direct: vec![],
            network: None,
            runtime: Arc::default(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.profile
    }

    fn view(&self, files: FileStore) -> Nova {
        Nova {
            dir: files.base().to_owned(),
            files,
            profile: self.profile.clone(),
            public: self.public.clone(),
            network: self.network.clone(),
            direct: self.direct.clone(),
            bridge: self.bridge.clone(),
            seen: self.seen.clone(),
            runtime: self.runtime.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn files_for_tests(&self) -> FileStore {
        self.files.clone()
    }

    fn clone(&self) -> Nova {
        self.view(self.files.clone())
    }

    fn realms(&self) -> Result<&access::Realms, String> {
        self.public.realms.as_deref().ok_or_else(|| "No private stores".into())
    }

    fn scopes(&self) -> Vec<Nova> {
        let mut all = vec![self.clone()];
        if self.dir == self.profile {
            all.extend(self.realms().map(|r| r.list()).unwrap_or_default().into_iter().map(|s| self.view(s)));
        }
        all
    }

    fn of(&self, id: &str) -> Nova {
        let holds = |node: &Nova| {
            index::local_index(&node.dir, id).is_some()
                || index::known_index(&node.dir, id).is_ok_and(|known| known.is_some())
        };
        self.scopes().into_iter().find(holds).unwrap_or_else(|| self.clone())
    }

    fn of_version(&self, version: &files::Hash) -> Nova {
        self.scopes().into_iter().find(|node| node.files.has(version)).unwrap_or_else(|| self.clone())
    }

    fn with_invite(
        &self,
        text: &str,
        run: impl FnOnce(&Nova, files::Hash, Option<&Secret>) -> Result<FetchOutcome, String>,
    ) -> Result<FetchOutcome, String> {
        let access::Invite { version, keys } = access::Invite::parse(text)?;
        let Some(key) = &keys.peering else {
            return run(&self.of_version(&version), version, keys.encryption.as_ref());
        };
        let (store, created) = self.realms()?.enter(key)?;
        let node = self.view(store);
        let result = run(&node, version, keys.encryption.as_ref());
        if created && !matches!(result, Ok(FetchOutcome::Done { .. })) {
            self.realms()?.discard(&node.files);
        }
        result
    }

    pub fn connect(&mut self, on_update: impl Fn(IndexUpdate) + Send + Sync + 'static) -> Result<(), String> {
        self.connect_with(DiscoveryConfig::from_env()?, on_update)
    }

    pub fn connect_with(
        &mut self,
        config: DiscoveryConfig,
        on_update: impl Fn(IndexUpdate) + Send + Sync + 'static,
    ) -> Result<(), String> {
        if self.network.is_some() {
            return Err("Already connected".into());
        }
        let server = Server::start(self.files.clone()).map_err(|e| e.to_string())?;
        let engine = SyncSet::new(self.files.clone(), on_update);
        let discovery = Arc::new(Discovery::configured(&server, engine.hooks(), config).map_err(|e| e.to_string())?);
        engine.attach(discovery.clone());
        let _ = self.files.routes.discovery.set(Arc::downgrade(&discovery));
        self.realms()?.attach(Arc::downgrade(&discovery));
        let settings = extensions::load(&self.profile)?;
        discovery.population.enable(settings.estimate_peers && !settings.private_peers_only);
        let stop = DownloadCancel::new();
        let replication = replication::maintain(self.files.clone(), Arc::downgrade(&discovery), stop.clone());
        self.network = Some(Arc::new(Network {
            discovery,
            _engine: engine,
            _server: server,
            stop,
            replication,
            seeding: OnceLock::new(),
            seeding_retry: Default::default(),
        }));
        Ok(())
    }

    pub fn start_service_workers(&self) -> Result<(), String> {
        let network = self.network.as_ref().ok_or("Not connected")?;
        let worker = self.start_seeding(network.stop.clone(), network.seeding_retry.clone()).map_err(protocol::err)?;
        network.seeding.set(worker).map_err(|_| "Already seeding".into())
    }

    /// A failed worker requires a restart. Network and torrent retries stay in process.
    pub fn service_workers_running(&self) -> bool {
        self.network.as_ref().is_some_and(|n| {
            !n._server.listener.is_finished()
                && n.discovery.running()
                && !n.replication.is_finished()
                && n.seeding.get().is_some_and(|w| !w.is_finished())
        })
    }

    pub fn service_workers(&self) -> Result<serde_json::Value, String> {
        let n = self.network.as_ref().ok_or("Not connected")?;
        Ok(serde_json::json!({
            "serving": !n._server.listener.is_finished(),
            "discovery": n.discovery.running() && !n.discovery.retrying(),
            "replication": !n.replication.is_finished(),
            "seeding": n.seeding.get().is_some_and(|w| !w.is_finished()) && !n.seeding_retry.load(std::sync::atomic::Ordering::Relaxed),
        }))
    }

    /// Stop scheduling work and release active transfers before the final quota checkpoint.
    pub fn shutdown_service(&self) {
        if let Some(n) = &self.network {
            n._server.stop_accepting();
            n.stop.cancel();
            n._engine.drain();
            if let Some(worker) = n.seeding.get() {
                worker.thread().unpark();
                while !worker.is_finished() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            replication::drain(self, &n.replication);
            n._server.slots.close();
            self.stop_bridge();
            n._server.slots.checkpoint();
        }
    }

    pub fn peer_id(&self) -> Option<String> {
        self.network.as_ref().map(|n| n.discovery.peer_id())
    }

    /// Saved preference, including when discovery is offline or private-only.
    pub fn peer_estimation_enabled(&self) -> Result<bool, String> {
        Ok(extensions::load(&self.profile)?.estimate_peers)
    }

    pub fn set_peer_estimation(&self, enabled: bool) -> Result<(), String> {
        let _lock = write_lock(&self.profile)?;
        let mut settings = extensions::load(&self.profile)?;
        settings.estimate_peers = enabled;
        extensions::save(&self.profile, &settings)?;
        if let Some(n) = &self.network {
            n.discovery.population.enable(enabled && !settings.private_peers_only);
        }
        Ok(())
    }

    /// Connected libp2p peers that do not advertise the Nova protocol.
    pub fn other_libp2p_peers(&self) -> usize {
        self.network.as_ref().map_or(0, |n| n.discovery.other_libp2p_peers())
    }

    /// Estimates must never affect placement or routing.
    pub fn peer_estimate(&self) -> Option<PeerEstimate> {
        let d = &self.network.as_ref()?.discovery;
        d.peer_estimate()
    }

    pub fn set_peers(&mut self, peers: Vec<std::net::SocketAddr>) {
        self.direct = peers
    }
    pub fn serve_direct(&self) -> Result<Server, String> {
        Server::direct(self.files.clone()).map_err(protocol::err)
    }
    fn addresses(&self) -> Vec<Endpoint> {
        let mut peers = vec![];
        if let Some(n) = &self.network {
            peers = n.discovery.block_addrs();
            if self.files.peering.is_some() {
                peers.retain(|p| !p.internet);
            }
        }
        if self.direct.is_empty() {
            return peers;
        }
        let mut seen: std::collections::HashSet<_> = peers.iter().map(|p| p.addr).collect();
        for &addr in &self.direct {
            if seen.insert(addr) {
                peers.push(addr.into());
            }
        }
        peers
    }
    fn fetcher(&self) -> Fetcher {
        Fetcher::new(self.files.clone(), self.addresses())
    }

    pub fn keys(&self) -> Result<Vec<KeyInfo>, String> {
        keys::list(&self.profile).map_err(|e| e.to_string())
    }

    pub fn generate_key(&self, name: &str, passphrase: Option<&str>) -> Result<KeyInfo, String> {
        self.generate_locked_key(name, passphrase.map_or(KeyLock::Keystore, KeyLock::Passphrase))
    }

    pub fn indexes(&self) -> Result<Vec<IndexSummary>, String> {
        let mut list: Vec<_> = self.scopes().iter().flat_map(|node| load_indexes(&node.files)).collect();
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(list)
    }

    /// Check a name before asking for anything else.
    pub fn check_index_name(&self, name: &str) -> Result<(), String> {
        index::validate_name(name).map(drop)
    }

    pub fn check_key_name(&self, name: &str) -> Result<(), String> {
        keys::validate_name(name).map_err(|e| e.to_string())
    }

    /// Check an index ID, version hash or invite.
    pub fn check_invite(&self, text: &str) -> Result<(), String> {
        validate_invite(text)
    }

    /// Check that a signing key opens, without using it.
    pub fn check_passphrase(&self, key: &str, passphrase: Option<&str>) -> Result<(), String> {
        keys::unlock(&self.profile, key, passphrase).map(drop).map_err(|e| e.to_string())
    }

    pub fn create_index(&self, name: &str) -> Result<IndexSummary, String> {
        self.create_here(name, None, None)
    }

    fn create_here(
        &self,
        name: &str,
        encryption: Option<&Secret>,
        policy: Option<&PublishingPolicy>,
    ) -> Result<IndexSummary, String> {
        let _lock = write_lock(&self.dir)?;
        let mark = encryption.map(|key| access::save_encryption_key(&self.dir, key)).transpose()?;
        let (id, path) = new_local_index(&self.dir, name, mark.as_ref())?;
        if let Some(policy) = policy {
            if let Err(e) = authority::store_draft(&path, policy) {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
        }
        summarize(&self.files, &id, &path)
    }

    pub fn rename_index(&self, id: &str, name: &str) -> Result<IndexSummary, String> {
        let node = self.of(id);
        let _lock = write_lock(&node.dir)?;
        let path = local_index(&node.dir, id)?;
        index::rename(&path, name)?;
        summarize(&node.files, id, &path)
    }

    /// Published objects remain accessible by hash after deletion.
    pub fn delete_index(&self, id: &str) -> Result<(), String> {
        let node = self.of(id);
        let _lock = write_lock(&node.dir)?;
        let path = local_index(&node.dir, id)?;
        node.remove_listing(&path, None)?;
        let _ = fs::remove_file(index::published_file(&node.dir, id));
        Ok(())
    }

    fn remove_listing(&self, path: &Path, file: Option<u64>) -> Result<(), String> {
        let seeds = self.unlisted_seeds(path, file)?;
        let remove = || match file {
            Some(id) => index::remove_file(path, id),
            None => fs::remove_file(path).map_err(|e| e.to_string()),
        };
        if seeds.is_empty() {
            return remove();
        }
        // If removing the listing fails, roll back the seed changes. Never delete the stored contents here.
        let mut db = torrent::ledger::open(&self.profile)?;
        let tx = db.transaction().map_err(protocol::err)?;
        for hash in seeds {
            torrent::ledger::retire_in(&tx, &hash)?;
        }
        remove()?;
        tx.commit().map_err(protocol::err)
    }

    pub fn remove_file(&self, id: &str, file_id: u64) -> Result<(), String> {
        let node = self.of(id);
        let _lock = write_lock(&node.dir)?;
        node.remove_listing(&local_index(&node.dir, id)?, Some(file_id))
    }

    pub fn remove_selected(&self, hit: &Hit) -> Result<(), String> {
        let node = self.of(&hit.index_id);
        let _lock = write_lock(&node.dir)?;
        let path = local_index(&node.dir, &hit.index_id)?;
        if self.file(&hit.index_id, hit.file.id)?.file != hit.file {
            return Err("The index changed. Select the file again.".into());
        }
        node.remove_listing(&path, Some(hit.file.id))
    }

    /// Add files, and folders as single entries.
    pub fn add_files(
        &self,
        id: &str,
        paths: &[PathBuf],
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Added, String> {
        let node = self.of(id);
        let path = local_index(&node.dir, id)?;
        let mark = index::meta(&path)?.encryption_mark()?;
        let reader = access::reader(&node.dir, mark.as_ref());
        serde_ipld_dagcbor::to_vec(&entry::Fields(fields.clone())).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        let mut added = Added::default();
        for source in paths {
            if source.is_dir() {
                let (entry, files, skipped) = node.read_folder(&reader, source, fields)?;
                added.skipped += skipped;
                rows.push((entry, files));
                continue;
            }
            let name = source
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("{} has no usable file name", source.display()))?;
            let (root, size, plain) = node.import(&reader, source).map_err(|e| format!("{name}: {e}"))?;
            rows.push((NewFile { plain, ..NewFile::native(name, root, size, fields.clone()) }, vec![]));
        }
        node.insert(&path, &reader, rows, fields, added)
    }

    pub fn import_torrents(
        &self,
        id: &str,
        paths: &[PathBuf],
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Added, String> {
        let index = self.torrent_index(id)?;
        serde_ipld_dagcbor::to_vec(&entry::Fields(fields.clone())).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        for path in paths {
            let bytes = torrent::magnet::read_file(path)?;
            rows.push(torrent::import(&self.files, &bytes, fields).map_err(|e| format!("{}: {e}", path.display()))?);
        }
        self.insert(&index, &access::Reader::Plain, rows, fields, Added::default())
    }

    /// The file of an index that torrents can be added to.
    fn torrent_index(&self, id: &str) -> Result<PathBuf, String> {
        let access = self.index_access(id)?;
        if access.peered || access.encrypted {
            return Err("Private indexes cannot hold torrents. BitTorrent would reveal and transfer the files outside your group.".into());
        }
        if !extensions::is_enabled(&self.profile, BITTORRENT) {
            return Err("Enable the BitTorrent bridge in Settings to import torrents.".into());
        }
        local_index(&self.dir, id)
    }

    /// What the BitTorrent client runs on.
    fn runtime(&self) -> Result<&tokio::runtime::Runtime, String> {
        if self.runtime.get().is_none() {
            let _ = self.runtime.set(tokio::runtime::Runtime::new().map_err(|e| e.to_string())?);
        }
        Ok(self.runtime.get().unwrap())
    }

    fn insert(
        &self,
        index: &Path,
        reader: &access::Reader,
        rows: Vec<(NewFile, Vec<FolderFile>)>,
        fields: &serde_json::Map<String, serde_json::Value>,
        mut added: Added,
    ) -> Result<Added, String> {
        seeding::remember(
            &self.dir,
            rows.iter()
                .flat_map(|(entry, members)| {
                    entry.root.map(|root| (root, entry.size)).into_iter().chain(
                        members.iter().filter_map(|m| Some((m.root.as_deref()?.as_slice().try_into().ok()?, m.size))),
                    )
                })
                .filter(|(root, _)| self.files.has(root)),
        )?;
        let mut new = Vec::new();
        for (mut entry, files) in rows {
            if !files.is_empty() || (entry.root.is_none() && entry.source.as_ref().is_some_and(|s| s.is_folder())) {
                let list = folder::save(&self.files, reader, &files).map_err(|e| format!("{}: {e}", entry.name))?;
                if !reader.encrypted() && self.link(index, &entry, &files, fields)? {
                    added.linked += 1;
                    continue;
                }
                entry.files = Some(list);
            }
            new.push(entry);
        }
        let _lock = write_lock(&self.dir)?;
        index::add_files(index, &new)?;
        added.added = new.len();
        Ok(added)
    }

    pub fn publish(&self, id: &str, key_name: &str, passphrase: Option<&str>) -> Result<Published, String> {
        self.publish_signed(id, &[(key_name, passphrase)], None)
    }

    /// Supply the version reviewed by the administrator with any policy change.
    /// None as the reviewed version means first publication only.
    pub fn publish_signed(
        &self,
        id: &str,
        credentials: &[(&str, Option<&str>)],
        mut change: Option<(Option<&str>, PublishingPolicy)>,
    ) -> Result<Published, String> {
        let node = self.of(id);
        let path = local_index(&node.dir, id)?;
        let before = index::load_published(&node.dir, id);
        let version = before.as_ref().map(|p| p.id.as_str());
        if let Some((expected, policy)) = &mut change {
            if *expected != version {
                return Err("Review the latest version before changing permissions".into());
            }
            policy.normalize()?;
        }
        if credentials.is_empty() || credentials.len() > 128 {
            return Err("Select 1 to 128 signing keys".into());
        }
        // Unlock before taking the write lock. System confirmation can wait for user input.
        let keys = credentials
            .iter()
            .map(|(name, pass)| keys::unlock(&self.profile, name, *pass).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let label = credentials.iter().map(|(k, _)| k.trim()).collect::<Vec<_>>().join(", ");
        let parent = node.publication(id)?;
        if let Some((hash, m)) = &parent {
            if m.authority.is_some() || change.is_some() {
                node.check_latest(*hash, m)?;
            }
        }
        let _lock = write_lock(&node.dir)?;
        if index::load_published(&node.dir, id).as_ref().map(|p| p.id.as_str()) != version {
            return Err("The published version changed. Review and try again.".into());
        }
        if parent.is_none() {
            if let Some(saved) = authority::draft_policy(&path)? {
                if change.as_ref().is_some_and(|(_, p)| p != &saved) {
                    return Err("Draft permissions changed. Review the publishing keys again.".into());
                }
                change = Some((None, saved));
            }
        }
        let next_id = index::open_ro(&path)?
            .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key='next_id'", [], |r| r.get::<_, i64>(0))
            .map_err(protocol::err)?;
        if let (Some((hash, m)), Some((_, policy))) = (&parent, &change) {
            if m.policy() == *policy {
                return Err("Permissions are unchanged".into());
            }
            let signed =
                m.clone().approve(policy.clone(), m.next_file_id().unwrap_or(next_id), &keys, Some((m, hash)))?;
            return record(&node, id, &label, &signed);
        }
        if node.dir == node.profile {
            index::separate_trackers(&path, &node.files)?;
        }
        if !self.is_publishable(id)? {
            return Err(format!("Nothing has changed since version {} of this index.", before.map_or(0, |p| p.seq)));
        }
        self.update_listed(&path)?;
        let meta = index::meta(&path)?;
        let marks = access::Marks { peering: node.files.realm(), encryption: meta.encryption_mark()? };
        let manifest = protocol::incremental::checked(&node.files, &path, |root, count| {
            let first = || Manifest::first(&meta.name, &root, count, marks, &keys[0]);
            let manifest = match parent {
                Some((hash, m)) => {
                    if m.marks()? != marks {
                        return Err("Index access keys changed".into());
                    }
                    if m.authority.is_some() {
                        first().approve(m.policy(), next_id, &keys, Some((&m, &hash)))?
                    } else if keys.len() == 1 {
                        Manifest::next(&m, &hash, &meta.name, &root, count, &keys[0])?
                    } else {
                        return Err("Configure publishing keys first".into());
                    }
                }
                None => match change {
                    Some((_, policy)) => first().approve(policy, next_id, &keys, None)?,
                    None if keys.len() == 1 => first(),
                    _ => return Err("Provide a publishing policy to start with multiple keys".into()),
                },
            };
            Ok(manifest)
        })?;
        record(&node, id, &label, &manifest)
    }

    pub fn followed(&self) -> Result<Vec<KnownIndex>, String> {
        let mut known = vec![];
        for node in self.scopes() {
            known.extend(index::known_indexes(&node.dir)?);
        }
        known.sort_by_key(|k| std::cmp::Reverse(k.updated_at));
        Ok(known)
    }

    pub fn unfollow(&self, index_id: &str) -> Result<(), String> {
        index::forget_index(&self.of(index_id).dir, index_id)
    }

    pub fn rebuild_search_dbs(&self) -> Result<usize, String> {
        let mut rebuilt = 0;
        for node in self.scopes() {
            rebuilt += sync::rebuild_search_dbs(&node.dir, &node.files)?;
        }
        Ok(rebuilt)
    }

    pub fn extensions(&self) -> Result<Vec<ExtensionState>, String> {
        extensions::states(&self.profile)
    }

    pub fn set_extension(&self, id: &str, enabled: bool) -> Result<(), String> {
        {
            let _lock = write_lock(&self.profile)?;
            extensions::set_enabled(&self.profile, id, enabled)?;
        }
        if id == BITTORRENT && !enabled {
            self.stop_bridge();
        }
        Ok(())
    }

    fn stop_bridge(&self) {
        if let Some(rt) = self.runtime.get() {
            rt.block_on(self.bridge.stop());
        }
    }

    pub fn set_option(&self, id: &str, option: &str, value: bool) -> Result<(), String> {
        let _lock = write_lock(&self.profile)?;
        extensions::set_option(&self.profile, id, option, value)
    }

    /// Check the signer policy only after verifying the chain.
    fn fetch_version(
        &self,
        id_hash: files::Hash,
        encryption: Option<&Secret>,
        policy: SignerPolicy<'_>,
        light: bool,
        listed: bool,
        mut report: impl FnMut(u64, u64),
    ) -> Result<FetchOutcome, String> {
        // A repeat follow by permanent ID starts from the verified local head,
        // including when it is the only copy still reachable.
        let requested = hex::encode(id_hash);
        let subscribed = index::known_index(&self.dir, &requested)?;
        let id_hash = match &subscribed {
            Some(known) => parse_hash(&known.version).ok_or("Invalid stored version")?,
            None => id_hash,
        };
        let id = hex::encode(id_hash);
        let files = &self.files;
        let data_dir = &self.dir;
        let mut fetcher = self.fetcher().routed(id_hash);
        let bytes = files.fetch_small(&mut fetcher, &id_hash).map_err(|e| match e {
            files::FetchError::NotFound(_) if files.peering.is_some() => {
                "No peer with this peering key offers that version. Check that another member is online.".into()
            }
            e => e.to_string(),
        })?;
        let manifest = Manifest::decode(&bytes)?;
        files.admits(&manifest)?;
        let mark = manifest.marks()?.encryption;
        match (&mark, encryption) {
            (None, Some(_)) => return Err("This index is not encrypted. Use an invite without an encryption key.".into()),
            (Some(mark), Some(key)) if !access::opens(key, mark) => {
                return Err("That encryption key belongs to a different index.".into())
            }
            (Some(mark), None) if !light && !access::reader(data_dir, Some(mark)).readable() => {
                return Err("This index is encrypted. Use an invite for readers, or follow it lightly to store it without reading it.".into())
            }
            _ => (),
        }
        let prior = index::known_index(data_dir, &hex::encode(manifest.index_id_or(&id_hash)?))?;
        let mut extends = prior.as_ref().is_none_or(|p| p.version == id);
        let chain = index::verify_chain(&manifest, &id_hash, &mut |hash| {
            extends |= prior.as_ref().is_some_and(|p| p.version == hex::encode(hash));
            files.fetch_small(&mut fetcher, hash).map_err(|e| e.to_string())
        })?;
        if !extends {
            return Err("Requested version is older than or conflicts with the followed head".into());
        }
        if subscribed.is_some() && chain.index_id != requested {
            return Err("Stored version belongs to a different index".into());
        }
        let signer = chain.signer.clone();
        if let Some(known) = index::known_index(data_dir, &chain.index_id)? {
            if known.signer != signer {
                return Err(format!(
                    "invalid: this index was previously signed by {}, now by {}",
                    known.signer, signer
                ));
            }
        }
        if let SignerPolicy::Publisher(approved) = policy {
            if approved.is_some_and(|key| key != signer) {
                return Ok(FetchOutcome::NeedsTrust { id, signer });
            }

            let own_key = keys::list(&self.profile).map_err(|e| e.to_string())?.iter().any(|k| k.public_key == signer);
            if !own_key && !index::is_trusted(&self.profile, &signer)? {
                if approved != Some(signer.as_str()) {
                    return Ok(FetchOutcome::NeedsTrust { id, signer });
                }
                index::trust_signer(&self.profile, &signer)?;
            }
        }

        if let Some(key) = encryption {
            access::save_encryption_key(data_dir, key)?;
        }

        // Only manifests have been read so far. Load metadata once, for the
        // newest reachable signed head. An explicit later version stays exact.
        let resolve = requested == chain.index_id || encryption.is_some() || files.peering.is_some() || listed;
        let newer = resolve.then(|| self.newer_head(id_hash, &chain, fetcher.last_source)).transpose()?.flatten();
        let (id_hash, manifest, chain, mut fetcher) = newer.unwrap_or((id_hash, manifest, chain, fetcher));
        let id = hex::encode(id_hash);
        if light {
            protocol::header(&mut fetcher, files, &manifest)?;
            index::remember_light(data_dir, &chain, &id)?;
            if let Some(peer) = fetcher.last_source {
                files.routes.note(id_hash, false, "", peer);
            }
            return Ok(FetchOutcome::Done {
                index: RemoteIndex {
                    id,
                    index_id: chain.index_id,
                    seq: chain.seq,
                    name: chain.name,
                    signer,
                    directory: hex::encode(manifest.directory_hash()?),
                    file_count: manifest.count,
                    files: vec![],
                },
            });
        }
        let path = sync::fetch_index_contents(&mut fetcher, files, data_dir, &id, &manifest, &mut report)?;
        index::remember_index(data_dir, &chain, &id, &chain.name)?;
        Ok(FetchOutcome::Done { index: remote_index(&id, chain.index_id, signer, &manifest, &path)? })
    }

    pub fn fetched_index(&self, version: &str) -> Result<RemoteIndex, String> {
        let hash = parse_hash(version).ok_or("bad version hash")?;
        let node = self.of_version(&hash);
        let files = &node.files;
        let version = hex::encode(hash);
        let bytes = files.get(&hash).map_err(|e| e.to_string())?.ok_or("that version's manifest is not stored")?;
        let manifest = Manifest::decode(&bytes)?;
        index::verify_chain(&manifest, &hash, &mut |h| {
            files.fetch_small(&mut files.clone(), h).map_err(protocol::err)
        })?;
        let path = index::fetched_file(&node.dir, &version);
        if !path.is_file() || index::meta(&path).is_err() {
            let mut local = files.clone();
            sync::fetch_index_contents(&mut local, files, &node.dir, &version, &manifest, &mut |_, _| {})
                .map_err(|e| format!("that version is not fully stored: {e}"))?;
        }
        let index_id = hex::encode(manifest.index_id_or(&hash)?);
        remote_index(&version, index_id, manifest.signer_hex(), &manifest, &path)
    }
}

fn local_index(data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !index::is_local_index_id(id) {
        return Err("Bad index id.".into());
    }
    index::local_index(data_dir, id).ok_or_else(|| "That index no longer exists.".into())
}

fn summarize(files: &FileStore, id: &str, path: &Path) -> Result<IndexSummary, String> {
    let data_dir = files.base();
    let meta = index::meta(path).map_err(|e| format!("{id}: {e}"))?;
    let stats = index::stats(path).map_err(|e| format!("{id}: {e}"))?;
    Ok(IndexSummary {
        id: id.to_string(),
        name: meta.name,
        path: path.display().to_string(),
        created_at: meta.created_at,
        file_count: stats.file_count,
        last_added_at: stats.last_added_at,
        published: index::load_published(data_dir, id),
        peered: files.peering.is_some(),
        encrypted: meta.encryption.is_some(),
    })
}

fn load_indexes(files: &FileStore) -> Vec<IndexSummary> {
    index::local_indexes(files.base()).into_iter().filter_map(|(id, path)| summarize(files, &id, &path).ok()).collect()
}

fn new_local_index(dir: &Path, name: &str, encryption: Option<&files::Hash>) -> Result<(String, PathBuf), String> {
    fs::create_dir_all(index::indexes_dir(dir)).map_err(|e| e.to_string())?;
    let id = format!("{:016x}", rand::random::<u64>());
    let path = index::local_index_file(dir, &id);
    index::create_encrypted(&path, name, encryption)?;
    Ok((id, path))
}

fn record(node: &Nova, id: &str, key_name: &str, manifest: &Manifest) -> Result<Published, String> {
    let (data_dir, store) = (&node.dir, &node.files);
    let root = manifest.directory_hash()?;
    let count = manifest.count;
    let (version, _) = store.import_bytes(&manifest.encode()).map_err(|e| e.to_string())?;

    let published = Published {
        id: hex::encode(version),
        directory: hex::encode(root),
        count,
        signer: manifest.signer_hex(),
        key_name: key_name.trim().to_string(),
        published_at: index::now_secs(),
        index_id: hex::encode(manifest.index_id_or(&version)?),
        seq: manifest.seq,
        prev: manifest.prev.as_ref().map(hex::encode),
    };
    let tmp = tempfile::NamedTempFile::new_in(index::indexes_dir(data_dir)).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(&tmp, &published).map_err(|e| e.to_string())?;
    tmp.persist(index::published_file(data_dir, id)).map_err(|e| e.to_string())?;
    Ok(published)
}

fn remote_index(
    version: &str,
    index_id: String,
    signer: String,
    manifest: &Manifest,
    path: &Path,
) -> Result<RemoteIndex, String> {
    let files = index::list_files(path, FILE_LIST_LIMIT).map_err(|e| format!("fetched index is not readable: {e}"))?;
    Ok(RemoteIndex {
        id: version.to_string(),
        index_id,
        seq: manifest.seq,
        name: manifest.name.clone(),
        signer,
        directory: hex::encode(manifest.directory_hash()?),
        file_count: index::stats(path).map_err(|e| format!("fetched index is not readable: {e}"))?.file_count,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-lib-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_startup_is_isolated_from_an_earlier_catalog() {
        let base = tempfile::tempdir().unwrap();
        let old = base.path().join("com.evan.nova");
        let id = "0123456789abcdef";
        fs::create_dir_all(index::indexes_dir(&old)).unwrap();
        let db = index::local_index_file(&old, id);
        index::create(&db, "Earlier library").unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("UPDATE meta SET value='3' WHERE key='version'; ALTER TABLE files ADD COLUMN legacy TEXT;")
            .unwrap();
        let original = fs::read(&db).unwrap();

        let default = || profile::default_profile(base.path(), Some(base.path())).unwrap();
        let current = Nova::open(default()).unwrap();
        let page = current.search(None, "", 1, 0).unwrap();
        assert!(page.complete && page.warnings.is_empty() && page.hits.is_empty());
        current.create_index("New library").unwrap();
        let reopened = Nova::open(default()).unwrap();
        assert_eq!(reopened.indexes().unwrap()[0].name, "New library");

        let explicit = Nova::open(&old).unwrap();
        let skipped = explicit.search(None, "", 1, 0).unwrap();
        assert!(!skipped.complete && skipped.coverage.is_empty());
        assert!(skipped.warnings[0].contains("Found schema 3"));
        assert!(index::list_files(&db, 1).is_err());
        assert!(index::stats(&db).is_err());
        assert!(index::add_file(&db, "x", &[1; 32], 1).is_err());
        assert_eq!(original, fs::read(db).unwrap());
    }

    #[test]
    fn many_named_indexes_coexist() {
        let dir = temp_dir("indexes");
        fs::create_dir_all(index::indexes_dir(&dir)).unwrap();
        let mut ids = Vec::new();
        for name in ["Photos", "Music", "Docs"] {
            let id = format!("{:016x}", rand::random::<u64>());
            index::create(&index::local_index_file(&dir, &id), name).unwrap();
            ids.push(id);
        }
        index::add_file(&index::local_index_file(&dir, &ids[1]), "song.mp3", &[3u8; 32], 99).unwrap();
        fs::write(index::indexes_dir(&dir).join("0000000000000000.parquet"), b"x").unwrap();
        fs::write(index::indexes_dir(&dir).join("notes.sqlite"), b"x").unwrap();

        let list = load_indexes(&FileStore::open(&dir.join("files")).unwrap());
        assert_eq!(list.len(), 3);
        let music = list.iter().find(|i| i.name == "Music").unwrap();
        assert_eq!(music.file_count, 1);
        assert!(music.published.is_none());
        assert!(list.iter().all(|i| i.id.len() == 16));

        assert!(local_index(&dir, "../../etc").is_err());
        assert!(local_index(&dir, "0000000000000000").is_err());
        assert!(local_index(&dir, &ids[0]).is_ok());
    }

    #[test]
    fn publish_builds_a_tree_a_fetcher_can_rebuild_from() {
        let dir = temp_dir("publish");
        let node = Nova::open(&dir).unwrap();
        let store = node.files.clone();
        keys::generate(&dir, "k", KeyLock::Keystore).unwrap();
        let (id, path) = new_local_index(&dir, "Photos", None).unwrap();
        let files: Vec<NewFile> = (0..30u32)
            .map(|i| {
                let data: Vec<u8> = (0..(1000 + i * 37)).map(|b| (b % 251) as u8).collect();
                let (root, size) = store.import_bytes(&data).unwrap();
                let mut fields = serde_json::Map::new();
                fields.insert("n".into(), i.into());
                NewFile::native(&format!("file-{i}.bin"), root, size, fields)
            })
            .collect();
        index::add_files(&path, &files).unwrap();

        let v0 = node.publish(&id, "k", None).unwrap();
        assert_eq!(v0.seq, 0);
        assert_eq!(v0.count, 30);
        assert_eq!(v0.index_id, v0.id);
        let manifest = Manifest::decode(&store.get(&parse_hash(&v0.id).unwrap()).unwrap().unwrap()).unwrap();
        assert_eq!(manifest.name, "Photos");
        assert_eq!(hex::encode(manifest.directory_hash().unwrap()), v0.directory);

        let follower = temp_dir("publish-follower");
        let follower_files = FileStore::open(&follower.join("files")).unwrap();
        let mut source = store.clone();
        let built =
            sync::fetch_index_contents(&mut source, &follower_files, &follower, &v0.id, &manifest, &mut |_, _| {})
                .unwrap();
        let theirs = index::all_files(&built).unwrap();
        let ours = index::all_files(&path).unwrap();
        assert_eq!(theirs.len(), 30);
        for (a, b) in ours.iter().zip(&theirs) {
            assert_eq!((&a.name, &a.root, a.size, &a.fields), (&b.name, &b.root, b.size, &b.fields));
        }
        assert_eq!(index::meta(&built).unwrap().name, "Photos");
        let remote = remote_index(&v0.id, v0.index_id.clone(), v0.signer.clone(), &manifest, &built).unwrap();
        assert_eq!(remote.file_count, 30);
        assert_eq!(remote.files.len(), FILE_LIST_LIMIT);

        let same = node.publish(&id, "k", None).unwrap_err();
        assert_eq!(same, "Nothing has changed since version 0 of this index.");
        index::rename(&path, "Pictures").unwrap();
        let again = node.publish(&id, "k", None).unwrap();
        assert_eq!(again.seq, 1);
        assert_eq!(again.directory, v0.directory);
        assert_eq!(again.prev.as_deref(), Some(v0.id.as_str()));
        index::add_file(&path, "extra.bin", &[4u8; 32], 4).unwrap();
        let v2 = node.publish(&id, "k", None).unwrap();
        assert_eq!((v2.seq, v2.count), (2, 31));
        assert_ne!(v2.directory, v0.directory);
        assert_eq!(v2.index_id, v0.id);

        let before = protocol::catalog(&store, &v2.id).unwrap().0;
        let victim = index::all_files(&path).unwrap()[10].id;
        index::remove_file(&path, victim).unwrap();
        assert!(index::remove_file(&path, victim).is_err());
        let v3 = node.publish(&id, "k", None).unwrap();
        assert_eq!(v3.count, 30);
        let after = protocol::catalog(&store, &v3.id).unwrap().0;
        let branches = |l: &protocol::Link| {
            let data = store.get(&l.hash().unwrap()).unwrap().unwrap();
            let protocol::Node::Branch(parts) = protocol::node(&data, l, "", false).unwrap() else { panic!() };
            parts.into_iter().map(|c| (c.digit, c.link)).collect::<std::collections::HashMap<_, _>>()
        };
        let a = branches(&before.metadata);
        let b = branches(&after.metadata);
        assert_eq!(a.iter().filter(|(digit, l)| b.get(digit) != Some(l)).count(), 1);
        let m3 = Manifest::decode(&store.get(&parse_hash(&v3.id).unwrap()).unwrap().unwrap()).unwrap();
        let built3 =
            sync::fetch_index_contents(&mut source, &follower_files, &follower, &v3.id, &m3, &mut |_, _| {}).unwrap();
        assert_eq!(index::all_files(&built3).unwrap().len(), 30);
        assert_eq!(remote_index(&v3.id, v3.index_id.clone(), v3.signer.clone(), &m3, &built3).unwrap().file_count, 30);
        index::add_file(&path, "later.bin", &[6u8; 32], 6).unwrap();
        assert_eq!(index::all_files(&path).unwrap().last().unwrap().id, 32);

        for f in index::all_files(&path).unwrap().iter().take(8) {
            index::remove_file(&path, f.id).unwrap();
        }
        let v4 = node.publish(&id, "k", None).unwrap();
        assert_eq!(v4.count, 23);
        let ids: Vec<u64> = index::all_files(&path).unwrap().iter().map(|f| f.id).collect();
        assert_eq!(ids, (9..=32).filter(|i| *i != victim).collect::<Vec<_>>());
        let conn = rusqlite::Connection::open(&path).unwrap();
        let orphans: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_fields WHERE file_id NOT IN (SELECT id FROM files)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphans, 0);
        let hits: i64 =
            conn.query_row("SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH 'later'", [], |r| r.get(0)).unwrap();
        assert_eq!(hits, 1);
    }
}

#[cfg(test)]
mod scale;
