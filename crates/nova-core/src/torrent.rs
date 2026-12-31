pub(crate) mod activity;
pub(crate) mod ledger;
mod local;
mod partial;
pub(crate) use partial::Partials;
pub(crate) mod magnet;
pub(crate) mod pieces;
use crate::router;
pub(crate) mod seeder;
pub(crate) mod seeding;
pub(crate) mod swarm;

mod discovery;
mod filter;
pub(crate) mod options;
mod queue;
mod tracker;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode, ListenerOptions, ManagedTorrent,
    Session, SessionOptions,
};
use serde_bytes::ByteBuf;
use serde_json::{Map, Value};

use crate::bencode;
use crate::entry::{Source, TorrentSource};
use crate::files::{FileStore, RangeSource};
use crate::folder::FolderFile;
use crate::index::NewFile;
use crate::throttle::Limits;

pub const TORRENTS_DIR: &str = "torrents";

/// Never use a metainfo path to migrate or remove files outside the legacy cache.
pub(crate) fn legacy_member(cache: &std::path::Path, member: &str) -> Option<std::path::PathBuf> {
    if !crate::folder::valid_path(member)
        || member.contains('\\')
        || !pieces::windows_path(member)
        || cache.is_symlink()
        || cache.parent()?.is_symlink()
    {
        return None;
    }
    let mut path = cache.to_owned();
    for part in member.split('/') {
        path.push(part);
        if path.is_symlink() {
            return None;
        }
    }
    Some(path)
}

pub(crate) const MAX_INFO_SIZE: u64 = 64 * 1024 * 1024;
const BLOCKED: &str = "\
nova:0.0.0.0-0.255.255.255
nova:127.0.0.0-127.255.255.255
nova:169.254.0.0-169.254.255.255
nova:224.0.0.0-255.255.255.255
nova:::-::1
nova:::ffff:127.0.0.0-::ffff:127.255.255.255
nova:::ffff:169.254.0.0-::ffff:169.254.255.255
nova:fe80::-febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff
nova:ff00::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff
";
const POLL: Duration = Duration::from_millis(400);
/// How long the client stays ready for another download.
const LINGER: Duration = Duration::from_secs(60);

/// Where BitTorrent peers reach this device. The seeder has this port and the client for downloads the next one. It
/// is chosen once, so that a router can be set up for it.
pub(crate) fn port(profile: &Path) -> Result<u16, String> {
    if let Some(port) = crate::extensions::load(profile)?.torrent_port {
        return Ok(port);
    }
    let _lock = crate::write_lock(profile)?;
    let mut settings = crate::extensions::load(profile)?;
    if let Some(port) = settings.torrent_port {
        return Ok(port);
    }
    // Below the ports that systems hand out to outgoing connections.
    // A restricted route checks availability on the chosen address when
    // opening the actual listener. Do not probe wildcard ports in that case.
    let free = |port: u16| {
        settings.connection.restricted() || std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).is_ok()
    };
    let random = || rand::random::<u16>() % 12_000 + 20_000;
    let port = (0..50).map(|_| random()).find(|&port| free(port) && free(port + 1)).unwrap_or_else(random);
    settings.torrent_port = Some(port);
    crate::extensions::save(profile, &settings)?;
    Ok(port)
}

/// How Nova names itself to trackers and peers, with its version and a random part.
fn peer_id() -> [u8; 20] {
    let mut id = *b"-NV0000-000000000000";
    for (digit, n) in id[3..7].iter_mut().zip(env!("CARGO_PKG_VERSION").bytes().filter(u8::is_ascii_digit)) {
        *digit = n;
    }
    id[8..].fill_with(|| b'a' + rand::random::<u8>() % 26);
    id
}

/// Read a torrent as one entry. Files are listed when it holds a folder.
pub fn import(
    store: &FileStore,
    bytes: &[u8],
    fields: &Map<String, Value>,
) -> Result<(NewFile, Vec<FolderFile>), String> {
    if bytes.len() as u64 > MAX_INFO_SIZE {
        return Err("Torrent metadata exceeds 64 MiB".into());
    }
    let torrent = bencode::parse_torrent(bytes)?;
    let v2 = matches!(torrent.pieces, bencode::PieceHashes::Merkle(_));
    if torrent.name.len() > 4096 {
        return Err("The torrent name is too long".into());
    }
    if torrent.info.len() as u64 > MAX_INFO_SIZE || torrent.piece_length > crate::protocol::MAX_BLOCK {
        return Err("Torrent dictionary and pieces are each limited to 64 MiB".into());
    }
    let mut files: Vec<_> = torrent
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.padding)
        .map(|(i, f)| FolderFile {
            file: Some(i as u64),
            path: f.path.split('/').filter(|part| !matches!(*part, "" | ".")).collect::<Vec<_>>().join("/"),
            root: None,
            size: f.length,
            plain: None,
        })
        .collect();
    let size = files.iter().try_fold(0u64, |n, f| n.checked_add(f.size)).ok_or("Torrent length overflow")?;
    let file = if torrent.folder {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        None
    } else {
        files.clear();
        Some(0)
    };
    let (info_root, info_size) = store.import_bytes(&torrent.info).map_err(|e| e.to_string())?;
    let trackers = ledger::separate(store.base(), &torrent.infohash, torrent.trackers, torrent.private)?;
    let mut all = Map::new();
    all.insert("infohash".into(), hex::encode(&torrent.infohash).into());
    all.insert("piece_length".into(), torrent.piece_length.into());
    all.extend(fields.clone());
    let source = TorrentSource {
        file,
        infohash: ByteBuf::from(torrent.infohash),
        trackers,
        info_root: ByteBuf::from(info_root.to_vec()),
        info_size,
    };
    let source = if v2 { Source::TorrentV2(source) } else { Source::Torrent(source) };
    let entry = NewFile { root: None, source: Some(source), ..NewFile::native(&torrent.name, [0; 32], size, all) };
    Ok((entry, files))
}

pub fn fetch_layout(
    source: &mut dyn RangeSource,
    files: &FileStore,
    t: &TorrentSource,
) -> Result<(pieces::Layout, Vec<u8>), String> {
    let root: [u8; 32] = t.info_root.as_slice().try_into().map_err(|_| "bad info root")?;
    let info =
        files.fetch_to_vec(source, &root, t.info_size, MAX_INFO_SIZE).map_err(|e| format!("torrent info: {e}"))?;
    Ok((pieces::Layout::parse(&info, t)?, info))
}

/// How long an address may take to answer. Most addresses in a swarm are dead, and each holds a connection until then.
const DIAL: Duration = Duration::from_secs(4);
/// Blocks of 16 KiB asked of a peer ahead, unless it takes fewer. The client's own 128 allow 14 MB/s at 150 ms.
const REQUESTS: usize = 512;

/// Counts something for as long as it lasts.
struct Count<'a>(&'a AtomicUsize);

impl<'a> Count<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Relaxed);
        Self(count)
    }
}

impl Drop for Count<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// The files of one torrent that downloads wait for.
#[derive(Default)]
struct Wanted {
    partials: Partials,
    stream: Option<(std::sync::Weak<ManagedTorrent>, tokio::runtime::Handle)>,
    /// By download.
    files: HashMap<u64, HashSet<usize>>,
    /// Finished files that are in the store now.
    taken: HashSet<usize>,
    /// Only one destination may verify and move a shared partial at a time.
    finishing: HashMap<usize, Arc<tokio::sync::Mutex<()>>>,
    /// Shared by downloads of the same torrent, including batches of tiny files.
    reported: Option<Instant>,
    counters: HashMap<String, (u64, u64)>,
}

pub struct Bridge {
    dir: PathBuf,
    queue: queue::Queue,
    session: Arc<tokio::sync::Mutex<Option<Arc<Session>>>>,
    opts: BridgeOptions,
    settings: Option<PathBuf>,
    /// By infohash. A torrent is in the client for as long as it is in here.
    wanted: Arc<Mutex<HashMap<Vec<u8>, Wanted>>>,
    /// Held while a torrent enters or leaves the client.
    gate: tokio::sync::Mutex<()>,
    searches: Arc<AtomicUsize>,
    // Reuse the peers that supplied magnet metadata for the actual download.
    candidates: Mutex<discovery::Candidates>,
    pub(crate) seeder: Mutex<Option<seeding::Active>>,
}

#[derive(Default, Clone)]
pub struct BridgeOptions {
    pub initial_peers: Vec<std::net::SocketAddr>,
    pub listen: bool,
    pub disable_dht: bool,
    /// Seed without trackers, the DHT or a router.
    pub offline: bool,
}

impl Bridge {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            settings: Some(data_dir.into()),
            ..Self::with_options(data_dir, BridgeOptions { listen: true, ..Default::default() })
        }
    }

    pub fn with_options(data_dir: &Path, opts: BridgeOptions) -> Self {
        Self {
            dir: data_dir.join(TORRENTS_DIR),
            queue: Default::default(),
            session: Default::default(),
            opts,
            settings: None,
            wanted: Default::default(),
            gate: Default::default(),
            searches: Default::default(),
            candidates: Default::default(),
            seeder: Default::default(),
        }
    }

    /// Borrow the active swarm without registering a second download, changing
    /// its file selection, or keeping the torrent alive after the last owner leaves.
    pub(crate) fn preview(&self, source: &TorrentSource) -> Option<Preview> {
        let file = usize::try_from(source.file?).ok()?;
        let wanted = self.wanted.lock().unwrap();
        let torrent = wanted.get(&source.infohash[..])?;
        if !torrent.files.values().any(|files| files.contains(&file)) {
            return None;
        }
        let (handle, runtime) = torrent.stream.as_ref()?;
        Some(Preview { handle: handle.upgrade()?, runtime: runtime.clone(), file })
    }

    /// The infohashes of all torrents that are being downloaded.
    pub(crate) fn downloading(&self) -> Vec<Vec<u8>> {
        let mut all: Vec<_> = self.wanted.lock().unwrap().keys().cloned().collect();
        all.sort();
        all
    }

    /// Do something with the folder of a torrent, unless a download uses it.
    pub(crate) fn while_idle<T>(&self, infohash: &[u8], work: impl FnOnce() -> T) -> Option<T> {
        let wanted = self.wanted.lock().unwrap();
        (!wanted.contains_key(infohash)).then(work)
    }

    /// Where to listen: at the port from the settings, or at any other while that is taken.
    /// Also returns whether a router has to let peers in there.
    fn listener(&self, policy: &crate::TorrentSettings) -> Result<(ListenerOptions, bool), String> {
        let mut options = ListenerOptions {
            mode: match policy.protocol {
                crate::PeerProtocol::Tcp => ListenerMode::TcpOnly,
                crate::PeerProtocol::Utp => ListenerMode::UtpOnly,
                crate::PeerProtocol::Both => ListenerMode::TcpAndUtp,
            },
            ..Default::default()
        };
        let mut port = 0;
        if let Some(profile) = &self.settings {
            port = self::port(profile)? + 1;
        }
        let (listener, fixed) = seeder::listen(port)?;
        options.listen_addr = listener.bind_addr();
        options.ipv4_only = options.listen_addr.is_ipv4();
        Ok((options, fixed && policy.connection.upnp && port != 0))
    }

    async fn session(&self) -> Result<Arc<Session>, String> {
        let mut slot = self.session.lock().await;
        // Check under the shutdown lock to avoid restarting a disabled bridge.
        if self.settings.as_ref().is_some_and(|dir| !crate::extensions::is_enabled(dir, crate::BITTORRENT)) {
            return Err("BitTorrent has been turned off.".into());
        }
        let policy = self.settings.as_deref().map(activity::settings).transpose()?.unwrap_or_default();
        if policy.connection.restricted() {
            return Err("BitTorrent connection changed. Retry the transfer.".into());
        }
        if let Some(session) = slot.as_ref() {
            return Ok(Arc::clone(session));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let blocklist_url = if self.settings.is_some() {
            let path = std::path::absolute(self.dir.join("blocked.p2p")).map_err(|e| e.to_string())?;
            let mut blocked = String::from(BLOCKED);
            for (start, end) in policy.ranges.iter() {
                blocked.push_str(&format!("filter:{start}-{end}\n"))
            }
            for ip in &policy.banned {
                blocked.push_str(&format!("nova:{ip}-{ip}\n"))
            }
            std::fs::write(&path, blocked).map_err(|e| e.to_string())?;
            Some(url::Url::from_file_path(&path).map_err(|_| "Invalid torrents folder")?.to_string())
        } else {
            None
        };
        let (listen, forward) = if self.opts.listen { Some(self.listener(&policy)?).unzip() } else { (None, None) };
        let limits = self.settings.as_ref().map(|dir| Limits::of(dir));
        let options = SessionOptions {
            blocklist_url,
            disable_local_service_discovery: !policy.local_discovery || policy.anonymous,
            connect: Some(librqbit::ConnectionOptions {
                enable_tcp: policy.protocol != crate::PeerProtocol::Utp,
                peer_opts: Some(librqbit::PeerConnectionOptions {
                    connect_timeout: Some(DIAL),
                    max_request_window: Some(REQUESTS),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            peer_limit: Some(options::cap(policy.connections_per_torrent).min(options::cap(policy.max_connections))),
            concurrent_init_limit: Some(options::cap(policy.max_checking)),
            peer_id: policy.anonymous.then(|| librqbit::dht::Id20::new(policy.peer_id())),
            client_name_and_version: policy.anonymous.then(String::new),
            dht: if self.opts.disable_dht || !policy.dht {
                None
            } else {
                Some(DhtSessionConfig {
                    bootstrap_addrs: Some(discovery::bootstrap()),
                    // A second CLI or desktop process may already have the last port.
                    port: Some(0),
                    persistence: self
                        .settings
                        .as_ref()
                        .filter(|_| !policy.anonymous)
                        .and_then(|_| discovery::persistence(&self.dir)),
                })
            },
            persistence: None,
            listen,
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: limits.as_ref().and_then(|l| l.up().outside()),
                download_bps: limits.as_ref().and_then(|l| l.down().outside()),
            },
            ..Default::default()
        };
        let session = Session::new_with_opts(self.dir.clone(), options)
            .await
            .map_err(|e| format!("starting the BitTorrent client: {e:#}"))?;
        if let Some(addr) = session.listen_addr().filter(|_| forward == Some(true)) {
            router::forward(
                addr.port(),
                policy.protocol != crate::PeerProtocol::Utp,
                policy.protocol != crate::PeerProtocol::Tcp,
                session.cancellation_token().child_token(),
            );
        }
        *slot = Some(Arc::clone(&session));
        if let Some(dir) = self.settings.clone() {
            // Another process may disable the bridge or change the limits during a download.
            let sessions = Arc::downgrade(&self.session);
            let active = Arc::downgrade(&session);
            let (wanted, searches) = (self.wanted.clone(), self.searches.clone());
            tokio::spawn(async move {
                let limits = Limits::of(&dir);
                let mut moved = (0, 0);
                let mut used = Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let (Some(sessions), Some(active)) = (sessions.upgrade(), active.upgrade()) else {
                        break;
                    };
                    let mut slot = sessions.lock().await;
                    if !slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, &active)) {
                        break;
                    }
                    if searches.load(Relaxed) > 0 || !wanted.lock().unwrap().is_empty() {
                        used = Instant::now();
                    }
                    let idle = used.elapsed() > LINGER;
                    if idle
                        || !crate::extensions::is_enabled(&dir, crate::BITTORRENT)
                        || !activity::settings(&dir).is_ok_and(|o| o == policy)
                    {
                        slot.take();
                        active.stop().await;
                        break;
                    }
                    let counters = active.stats_snapshot().counters;
                    let now = (counters.fetched_bytes, counters.uploaded_bytes);
                    let (down, up) = (limits.down(), limits.up());
                    down.note(now.0.saturating_sub(moved.0) as usize);
                    up.note(now.1.saturating_sub(moved.1) as usize);
                    // Setting a limit also refills it.
                    let (down, up) = (down.outside(), up.outside());
                    if active.ratelimits.get_download_bps() != down {
                        active.ratelimits.set_download_bps(down);
                    }
                    if active.ratelimits.get_upload_bps() != up {
                        active.ratelimits.set_upload_bps(up);
                    }
                    moved = now;
                }
            });
        }
        Ok(session)
    }

    #[cfg(test)]
    pub async fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.session.lock().await.as_ref().and_then(|s| s.listen_addr())
    }

    pub async fn stop(&self) {
        self.candidates.lock().unwrap().clear();
        if let Some(session) = self.session.lock().await.take() {
            session.stop().await;
        }
    }

    /// Have the client download these files of a torrent together. They are given up when the result is dropped.
    pub async fn join(
        self: &Arc<Self>,
        info: &[u8],
        t: &TorrentSource,
        files: Vec<Member>,
        prepare: impl FnOnce() -> Result<Partials, String>,
    ) -> Result<Managed, String> {
        let _gate = self.gate.lock().await;
        let session = self.session().await?;
        let policy = self.settings.as_deref().map(activity::settings).transpose()?.unwrap_or_default();
        if policy.connection.restricted() {
            return Err("Connection changed. Retry the transfer.".into());
        }
        let trackers = swarm::public_trackers(&t.trackers, &policy).await;
        let bytes = bencode::torrent_file(info, &trackers)?;
        let mut initial = self.opts.initial_peers.clone();
        initial.extend(self.candidates.lock().unwrap().take(&t.infohash, &policy));
        let (key, user) = (t.infohash.to_vec(), rand::random());
        let existing = self.wanted.lock().unwrap().get(&key).map(|w| w.partials.clone());
        let partials = match existing {
            Some(paths) => paths,
            None => prepare()?,
        };
        let union: Vec<_> = {
            let mut wanted = self.wanted.lock().unwrap();
            let torrent = wanted.entry(key.clone()).or_default();
            torrent.partials = partials.clone();
            torrent.files.insert(user, files.iter().map(|m| m.file).collect());
            torrent.files.values().flatten().copied().collect::<HashSet<_>>().into_iter().collect()
        };
        let opts = AddTorrentOptions {
            storage_factory: Some(Box::new(partials.clone())),
            only_files: Some(union),
            overwrite: true,
            output_folder: Some(
                partials
                    .1
                    .as_ref()
                    .map(|dir| dir.path().to_owned())
                    .unwrap_or_else(|| self.dir.join(hex::encode(&key)))
                    .to_string_lossy()
                    .into_owned(),
            ),
            initial_peers: (!initial.is_empty()).then_some(initial),
            ..Default::default()
        };
        let added = match session.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
            Ok(AddTorrentResponse::Added(id, handle) | AddTorrentResponse::AlreadyManaged(id, handle)) => {
                Ok((id, handle))
            }
            Ok(AddTorrentResponse::ListOnly(_)) => Err("unexpected list-only response".into()),
            Err(e) => Err(format!("{e:#}")),
        };
        let (id, handle) = added.inspect_err(|_| {
            self.forget(&key, user);
        })?;
        if let Some(active) = self.wanted.lock().unwrap().get_mut(&key) {
            active.stream = Some((Arc::downgrade(&handle), tokio::runtime::Handle::current()));
        }
        let private = handle.with_metadata(|m| m.info.info().private).unwrap_or(true);
        let sources = discovery::Sources::managed(&policy, private, &trackers);
        let share = Share { partials, bridge: self.clone(), session, handle, id, key, user, sources };
        Ok(Managed { share: Arc::new(share), files: files.into(), runtime: tokio::runtime::Handle::current() })
    }

    /// Returns whether someone else still wants the torrent.
    fn forget(&self, key: &[u8], user: u64) -> bool {
        let mut wanted = self.wanted.lock().unwrap();
        let Some(torrent) = wanted.get_mut(key) else { return false };
        torrent.files.remove(&user);
        if torrent.files.is_empty() {
            wanted.remove(key);
            return false;
        }
        true
    }
}

pub(crate) struct Preview {
    handle: Arc<ManagedTorrent>,
    runtime: tokio::runtime::Handle,
    file: usize,
}

impl Preview {
    pub(crate) fn range(&self, offset: u64, size: u64, limit: u64) -> Result<std::ops::Range<u64>, String> {
        self.handle
            .with_metadata(|m| {
                let file =
                    m.file_infos.get(self.file).filter(|f| f.len == size).ok_or("Torrent preview size mismatch")?;
                let unit = u64::from(m.lengths().default_piece_length());
                let within = (file.offset_in_torrent + offset) % unit;
                let start = offset.saturating_sub(within % limit);
                Ok(start..size.min(start + limit).min(offset + unit - within))
            })
            .map_err(crate::protocol::err)?
    }

    /// FileStream checks the verified piece bitmap and gives the requested
    /// position scheduling priority. Never read holes in a preallocated file.
    pub(crate) fn read(
        self,
        part: &std::ops::Range<u64>,
        size: u64,
        cancel: &crate::DownloadCancel,
    ) -> Result<Vec<u8>, String> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let read = async {
            self.handle.wait_until_initialized().await.map_err(crate::protocol::err)?;
            if self.handle.with_metadata(|m| m.file_infos.get(self.file).map(|f| f.len)).ok() != Some(Some(size)) {
                return Err("Torrent preview size mismatch".to_string());
            }
            let mut stream = self.handle.stream(self.file).await.map_err(crate::protocol::err)?;
            stream.seek(std::io::SeekFrom::Start(part.start)).await.map_err(crate::protocol::err)?;
            let mut data = vec![0; (part.end - part.start) as usize];
            stream.read_exact(&mut data).await.map_err(crate::protocol::err)?;
            Ok(data)
        };
        self.runtime.block_on(async {
            tokio::select! {
                _ = cancel.cancelled() => Err(crate::DOWNLOAD_CANCELLED.into()),
                result = tokio::time::timeout(Duration::from_secs(20), read) =>
                    result.map_err(|_| "Waiting for torrent pieces".to_string())?,
            }
        })
    }
}

/// A file of a torrent that a download wants, by its place among the files of the download and in the torrent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Member {
    pub row: usize,
    pub file: usize,
    pub size: u64,
}

struct Share {
    partials: Partials,
    bridge: Arc<Bridge>,
    session: Arc<Session>,
    handle: Arc<ManagedTorrent>,
    id: usize,
    key: Vec<u8>,
    user: u64,
    sources: discovery::Sources,
}

/// A download's share in a torrent of the client.
pub(crate) struct Managed {
    share: Arc<Share>,
    files: Mutex<Vec<Member>>,
    runtime: tokio::runtime::Handle,
}

impl Share {
    /// Bring the client in line with what all downloads want of this torrent now.
    async fn apply(&self) -> Result<(), String> {
        self.handle.wait_until_initialized().await.map_err(|e| format!("{e:#}"))?;
        let _gate = self.bridge.gate.lock().await;
        let union: HashSet<usize> = match self.bridge.wanted.lock().unwrap().get(&self.key) {
            Some(torrent) => torrent.files.values().flatten().copied().collect(),
            None => return Ok(()),
        };
        let failed = |e| format!("{e:#}");
        if union.is_empty() {
            if !self.handle.is_paused() {
                self.session.pause(&self.handle).await.map_err(failed)?;
                if let Some(dir) = &self.bridge.settings {
                    activity::download(dir, &self.key, None, 0);
                }
            }
            return Ok(());
        }
        let now: Option<HashSet<_>> = self.handle.only_files().map(|files| files.into_iter().collect());
        if now.is_none_or(|now| now != union) {
            self.session.update_only_files(&self.handle, &union).await.map_err(failed)?;
        }
        if self.handle.is_paused() {
            self.session.unpause(&self.handle).await.map_err(failed)?;
        }
        Ok(())
    }

    fn report_due(&self) -> Option<f64> {
        let mut wanted = self.bridge.wanted.lock().unwrap();
        let torrent = wanted.get_mut(&self.key)?;
        if torrent.reported.is_some_and(|last| last.elapsed() < Duration::from_secs(1)) {
            return None;
        }
        Some(torrent.reported.replace(Instant::now()).map_or(1., |last| last.elapsed().as_secs_f64()))
    }

    fn want(&self, files: HashSet<usize>) {
        if let Some(torrent) = self.bridge.wanted.lock().unwrap().get_mut(&self.key) {
            torrent.files.insert(self.user, files);
        }
    }

    /// How much the client has of each file. Its own count stops at an empty file, so that a file after one that shares
    /// a piece with a file before it never becomes complete.
    fn progress(&self) -> Vec<u64> {
        let api = librqbit::Api::new(self.session.clone(), None);
        let Ok((have, _)) = api.api_dump_haves(TorrentIdOrHash::Id(self.id)) else { return vec![] };
        let progress = self.handle.with_metadata(|m| {
            let unit = u64::from(m.lengths().default_piece_length());
            let files = m.file_infos.iter().map(|f| {
                let (start, end) = (f.offset_in_torrent, f.offset_in_torrent + f.len);
                let pieces = f.piece_range_usize().filter(|i| have[*i]).map(|i| i as u64 * unit);
                pieces.map(|at| end.min(at + unit).saturating_sub(start.max(at))).sum()
            });
            files.collect()
        });
        progress.unwrap_or_default()
    }

    /// Whether the folder has parts of files that are still to be finished. Pieces that reach into a finished file
    /// do not count.
    fn is_partial(&self, taken: &HashSet<usize>) -> bool {
        let api = librqbit::Api::new(self.session.clone(), None);
        let Ok((bits, _)) = api.api_dump_haves(TorrentIdOrHash::Id(self.id)) else { return true };
        let left = self.handle.with_metadata(|m| {
            let mut done = vec![false; bits.len()];
            for (_, file) in m.file_infos.iter().enumerate().filter(|(i, _)| taken.contains(i)) {
                done[file.piece_range_usize()].fill(true);
            }
            bits.iter().zip(done).any(|(have, done)| *have && !done)
        });
        left.unwrap_or(true)
    }

    async fn leave(&self) {
        let gate = self.bridge.gate.lock().await;
        let taken = self.bridge.wanted.lock().unwrap().get(&self.key).map(|t| t.taken.clone()).unwrap_or_default();
        let partial = self.is_partial(&taken);
        if self.bridge.forget(&self.key, self.user) {
            drop(gate);
            let _ = self.apply().await;
            return;
        }
        if let Some(dir) = &self.bridge.settings {
            activity::download(dir, &self.key, None, self.handle.stats().uploaded_bytes);
        }
        let _ = self.session.delete(TorrentIdOrHash::Id(self.id), false).await;
        if partial || self.partials.1.is_some() {
            return;
        }
        let folder = self.bridge.dir.join(hex::encode(&self.key));
        for _ in 0..20 {
            // Windows keeps a file for as long as the client has it open.
            if std::fs::remove_dir_all(&folder).is_ok() || !folder.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Gets how much there is of the file, which parts of it, and how much of each file in the torrent.
type Received<'a> = dyn FnMut(u64, Option<crate::BlockMap>, &[u64]) + Send + 'a;

impl Managed {
    pub async fn claim(
        &self,
        number: u64,
        cancel: &crate::DownloadCancel,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        let lock = {
            let mut wanted = self.share.bridge.wanted.lock().unwrap();
            let torrent = wanted.get_mut(&self.share.key).ok_or("Torrent session ended")?;
            torrent.finishing.entry(number as usize).or_default().clone()
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(crate::DOWNLOAD_CANCELLED.into()),
            guard = lock.lock_owned() => Ok(guard),
        }
    }

    pub fn is_partial_path(&self, number: u64) -> bool {
        self.share.partials.0.contains_key(&(number as usize))
    }

    /// Change which files to download.
    pub fn select(&self, files: Vec<Member>) -> Result<(), String> {
        self.share.want(files.iter().map(|m| m.file).collect());
        *self.files.lock().unwrap() = files;
        self.runtime.block_on(self.share.apply())
    }

    /// Stop downloading, unless files are selected again at once.
    pub fn release(&self) {
        self.share.want(HashSet::new());
        let share = Arc::downgrade(&self.share);
        self.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if let Some(share) = share.upgrade() {
                if let Err(e) = share.apply().await {
                    eprintln!("BitTorrent: {e}");
                }
            }
        });
    }

    /// Whether the client has a part of this file.
    pub fn has_begun(&self, file: u64) -> bool {
        self.share.progress().get(file as usize).is_some_and(|n| *n > 0)
    }

    /// Wait for one file, which is still in the client's folder then. Returns none if others that this download
    /// wants are finished before it. Progress also gets how much there is of each file.
    pub async fn receive(
        &self,
        file: u64,
        size: u64,
        cancel: &crate::DownloadCancel,
        progress: &mut Received<'_>,
    ) -> Result<Option<PathBuf>, String> {
        let Share { bridge, session, handle, id, .. } = &*self.share;
        let file = file as usize;
        let receive = async {
            let (relative, len, pieces, unit) = handle
                .with_metadata(|m| {
                    m.file_infos.get(file).map(|f| {
                        (f.relative_filename.clone(), f.len, f.piece_range_usize(), m.lengths().default_piece_length())
                    })
                })
                .map_err(|e| format!("{e:#}"))?
                .ok_or_else(|| format!("the torrent has no file {file}"))?;
            if len != size {
                return Err(format!("the torrent says this file is {len} bytes, the index says {size}"));
            }
            handle.wait_until_initialized().await.map_err(|e| format!("{e:#}"))?;
            let api = librqbit::Api::new(session.clone(), None);
            loop {
                if !bridge.session.lock().await.as_ref().is_some_and(|s| Arc::ptr_eq(s, session)) {
                    return Err("BitTorrent has been turned off.".into());
                }
                let stats = handle.stats();
                if let Some(err) = stats.error {
                    return Err(format!("torrent download failed: {err}"));
                }
                if let (Some(dir), Some(seconds)) = (bridge.settings.as_ref(), self.share.report_due()) {
                    let mut clients = HashMap::new();
                    let counters: HashMap<_, _> = api
                        .api_peer_stats(TorrentIdOrHash::Id(*id), Default::default())
                        .map(|p| {
                            p.peers
                                .into_iter()
                                .map(|(addr, p)| {
                                    if let Some(name) = p.client_name.as_deref().and_then(crate::traffic::client_name) {
                                        clients.insert(addr.clone(), name);
                                    }
                                    (addr, (p.counters.fetched_bytes, p.counters.uploaded_bytes))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut peers: Vec<_> = counters.keys().cloned().collect();
                    peers.sort();
                    let mut rates = HashMap::new();
                    if let Some(torrent) = bridge.wanted.lock().unwrap().get_mut(&self.share.key) {
                        let rate = |n: u64| (n as f64 / seconds) as u64;
                        for (addr, &(down, up)) in &counters {
                            let (d, u) = torrent.counters.get(addr).copied().unwrap_or_default();
                            rates.insert(addr.clone(), (rate(down.saturating_sub(d)), rate(up.saturating_sub(u))));
                        }
                        torrent.counters = counters;
                    }
                    let rate = stats.live.as_ref().map_or(0, |l| l.download_speed.as_bytes());
                    let eta = (rate > 0).then(|| stats.total_bytes.saturating_sub(stats.progress_bytes).div_ceil(rate));
                    let mut discovery = self.share.sources.clone();
                    if let Some(stats) = &stats.live {
                        let counts = &stats.snapshot.peer_stats;
                        discovery.seen = counts.seen as usize;
                        discovery.connecting = counts.connecting as usize;
                    }
                    if discovery.dht_nodes.is_some() {
                        discovery.dht_nodes = session.get_dht().map(discovery::nodes);
                    }
                    let live = activity::Live {
                        clients,
                        peers,
                        rates,
                        eta,
                        uploaded: stats.uploaded_bytes,
                        discovery: Some(discovery),
                        ..Default::default()
                    };
                    activity::download(dir, &self.share.key, Some(live), 0);
                }
                let files = self.share.progress();
                let done = files.get(file).copied().unwrap_or(0).min(size);
                let map = api.api_dump_haves(TorrentIdOrHash::Id(*id)).ok().and_then(|(bits, _)| {
                    let have = bits.get(pieces.clone())?;
                    Some(crate::BlockMap::torrent(size, unit.into(), have.len() as u64, |range| {
                        have[range].count_ones() as u32
                    }))
                });
                progress(done, map, &files);
                if done == size {
                    return Ok(Some(
                        self.share
                            .partials
                            .0
                            .get(&file)
                            .cloned()
                            .unwrap_or_else(|| handle.output_folder().join(relative)),
                    ));
                }
                if !self.finished(&files, file).is_empty() {
                    return Ok(None);
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(crate::DOWNLOAD_CANCELLED.into()),
            result = receive => result,
        }
    }

    /// The selected files that the client has all of, except one.
    fn finished(&self, progress: &[u64], but: usize) -> Vec<Member> {
        let files = self.files.lock().unwrap();
        files.iter().filter(|m| m.file != but && progress.get(m.file) == Some(&m.size)).copied().collect()
    }

    /// The selected files that can be moved out of the client's folder now.
    pub fn ready(&self) -> Vec<Member> {
        self.finished(&self.share.progress(), usize::MAX)
    }

    pub fn selected(&self) -> Vec<Member> {
        self.files.lock().unwrap().clone()
    }

    /// Note that a finished file was moved out of the client's folder, or is here in another way.
    pub fn took(&self, file: u64) {
        self.files.lock().unwrap().retain(|m| m.file != file as usize);
        if let Some(torrent) = self.share.bridge.wanted.lock().unwrap().get_mut(&self.share.key) {
            torrent.taken.insert(file as usize);
            torrent.finishing.remove(&(file as usize));
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        let leave = self.share.leave();
        match tokio::runtime::Handle::try_current() {
            Ok(_) => tokio::task::block_in_place(|| self.runtime.block_on(leave)),
            Err(_) => self.runtime.block_on(leave),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::tests::sample_torrent;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-torrent-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_records_one_folder_with_the_info_stored() {
        let dir = temp_dir("import");
        let store = FileStore::open(&dir.join("files")).unwrap();
        let custom = Map::from_iter([("year".to_string(), 2024.into()), ("piece_length".to_string(), "mine".into())]);
        let (entry, files) = import(&store, &sample_torrent(), &custom).unwrap();
        assert_eq!((entry.name.as_str(), entry.size, entry.root), ("sample", 150, None));
        assert_eq!((&entry.fields["year"], &entry.fields["piece_length"]), (&2024.into(), &"mine".into()));
        let rows: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.file, f.size)).collect();
        // Indices are the torrent's own. Padding counts but is not listed.
        assert_eq!(rows, [("b.bin", Some(2), 50), ("dir/a.txt", Some(0), 100)]);
        let Some(Source::Torrent(t)) = &entry.source else { panic!("torrent source") };
        assert_eq!((t.file, t.trackers.len()), (None, 2));
        assert_eq!(hex::encode(&t.infohash), entry.fields["infohash"]);

        let single =
            b"d8:announce3:x:y4:infod6:lengthi7e4:name5:one.b12:piece lengthi16e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        let (one, list) = import(&store, single, &Map::new()).unwrap();
        assert!(list.is_empty() && !one.source.as_ref().unwrap().is_folder());
        assert_eq!((one.name.as_str(), one.size), ("one.b", 7));

        let mut source = store.clone();
        let client = FileStore::open(&dir.join("client-files")).unwrap();
        let (_, info) = fetch_layout(&mut source, &client, t).unwrap();
        assert_eq!(bencode::infohash(&info).as_slice(), t.infohash.as_slice());
        let mut wrong = t.clone();
        wrong.infohash = ByteBuf::from(vec![0u8; 20]);
        assert!(fetch_layout(&mut source, &client, &wrong).err().unwrap().contains("does not match"));
        let mut huge = t.clone();
        huge.info_size = MAX_INFO_SIZE + 1;
        assert!(fetch_layout(&mut source, &client, &huge).is_err());
        assert!(import(&store, b"not a torrent", &Map::new()).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_external_settings_change_stops_an_active_session() {
        let root = tempfile::tempdir().unwrap();
        let node = crate::Nova::open(root.path()).unwrap();
        let mut bridge = Bridge::new(root.path());
        bridge.opts.disable_dht = true;
        node.set_extension(crate::BITTORRENT, false).unwrap();
        assert!(bridge.session().await.is_err());
        node.set_extension(crate::BITTORRENT, true).unwrap();
        bridge.session().await.unwrap();
        assert!(bridge.listen_addr().await.is_some());
        let blocked = bridge.session().await.unwrap().blocklist.len();
        assert_eq!(blocked, BLOCKED.lines().count(), "every range must parse");
        node.set_extension(crate::BITTORRENT, false).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while bridge.listen_addr().await.is_some() {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn downloads_a_file_from_a_seeding_peer() {
        let seed_dir = temp_dir("seed");
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let shared = seed_dir.join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("big.bin"), &content).unwrap();
        fs::write(shared.join("small.txt"), b"hello torrent").unwrap();

        let seeder =
            Bridge::with_options(&seed_dir, BridgeOptions { listen: true, disable_dht: true, ..Default::default() });
        let seed_session = seeder.session().await.unwrap();
        let (created, _handle) = seed_session
            .create_and_serve_torrent(
                &shared,
                librqbit::CreateTorrentOptions { name: Some("shared"), trackers: vec![], piece_length: Some(16384) },
            )
            .await
            .unwrap();
        let torrent_bytes = created.as_bytes().unwrap();
        let seed_addr = seed_session.listen_addr().expect("seeder listens");
        let peer = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, seed_addr.port()));

        let pub_dir = temp_dir("publisher");
        let store = FileStore::open(&pub_dir.join("files")).unwrap();
        let (entry, files) = import(&store, &torrent_bytes, &Map::new()).unwrap();
        let big = files.iter().find(|f| f.path == "big.bin").unwrap();
        let Some(Source::Torrent(t)) = entry.source else { panic!() };
        let t = &TorrentSource { file: big.file, ..t };

        let client_dir = temp_dir("client");
        let mut source = store.clone();
        let (_, info) = fetch_layout(&mut source, &FileStore::open(&client_dir.join("files")).unwrap(), t).unwrap();
        let waiting =
            Bridge::with_options(&temp_dir("waiting"), BridgeOptions { disable_dht: true, ..Default::default() });
        let cancel = crate::DownloadCancel::new();
        let number = big.file.unwrap();
        let member = Member { row: 0, file: number as usize, size: big.size };
        let waiting = Arc::new(waiting);
        let managed = waiting.join(&info, t, vec![member], || Ok(Partials::default())).await.unwrap();
        let mut stop = |_: u64, _: Option<crate::BlockMap>, _: &[u64]| cancel.cancel();
        let stopped =
            tokio::time::timeout(Duration::from_secs(10), managed.receive(number, big.size, &cancel, &mut stop))
                .await
                .unwrap();
        assert_eq!(stopped.unwrap_err(), crate::DOWNLOAD_CANCELLED);
        assert_eq!(waiting.downloading(), [t.infohash.to_vec()]);
        drop(managed);
        assert!(waiting.downloading().is_empty());
        assert_eq!(waiting.session().await.unwrap().with_torrents(|torrents| torrents.count()), 0);
        waiting.stop().await;
        let bridge = Arc::new(Bridge::with_options(
            &client_dir,
            BridgeOptions { initial_peers: vec![peer], disable_dht: true, ..Default::default() },
        ));
        let cancel = crate::DownloadCancel::new();
        let managed = bridge.join(&info, t, vec![member], || Ok(Partials::default())).await.unwrap();
        let mut last = 0;
        let mut progress = |n: u64, blocks: Option<crate::BlockMap>, all: &[u64]| {
            last = n;
            assert_eq!(all.len(), 2);
            if n == big.size {
                let b = blocks.unwrap();
                assert_eq!(b.counts().downloaded, b.total());
                assert_eq!(b.block_bytes(), 16384);
            }
        };
        let path = managed.receive(number, big.size, &cancel, &mut progress).await.unwrap().unwrap();
        assert_eq!(fs::read(&path).unwrap(), content);
        assert_eq!(last, content.len() as u64);
        assert!(path.starts_with(client_dir.join(TORRENTS_DIR)));
        let error = managed.receive(number, big.size + 1, &cancel, &mut |_, _, _| {}).await.unwrap_err();
        assert!(error.contains("bytes"), "{error}");
        // Concurrent destinations share the claim even with different handles.
        let other = bridge.join(&info, t, vec![member], || unreachable!()).await.unwrap();
        let guard = managed.claim(number, &cancel).await.unwrap();
        let stopped = cancel.child_token();
        {
            let wait = other.claim(number, &stopped);
            futures::pin_mut!(wait);
            assert!(futures::poll!(&mut wait).is_pending());
            stopped.cancel();
            assert_eq!(wait.await.unwrap_err(), crate::DOWNLOAD_CANCELLED);
        }
        drop(guard);
        drop(other.claim(number, &cancel).await.unwrap());
        drop(other);
        // A finished file is moved out, and nothing else of the torrent stays.
        let files = FileStore::open(&client_dir.join("files")).unwrap();
        let out = client_dir.join("output");
        fs::rename(&path, &out).unwrap();
        let (root, _) = files.verify(&out, None, Some(&cancel)).unwrap();
        files.track(&root, &out).unwrap();
        assert_eq!(files.get(&root).unwrap().unwrap(), content);
        managed.took(number);
        drop(managed);
        assert!(!client_dir.join(TORRENTS_DIR).join(hex::encode(&t.infohash)).exists());

        bridge.stop().await;
        assert!(bridge.listen_addr().await.is_none());
        seeder.stop().await;
    }
}

#[cfg(test)]
mod preservation_tests {
    use super::*;
    use crate::{protocol, replication::Policy, Nova, BITTORRENT};
    use std::{
        fs,
        net::{Ipv4Addr, SocketAddr},
    };
    fn local(port: u16) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, port).into()
    }

    #[test]
    fn bounded_swarm_bootstrap_then_nova_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let seed = Bridge::with_options(
            &root.join("seed"),
            BridgeOptions { listen: true, disable_dht: true, ..Default::default() },
        );
        let dir = root.join("contents");
        fs::create_dir(&dir).unwrap();
        let content = (0..270123u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        fs::write(dir.join("main.bin"), &content).unwrap();
        fs::write(dir.join("edge.txt"), b"shared edge").unwrap();
        let session = rt.block_on(seed.session()).unwrap();
        let (torrent, _handle) = rt
            .block_on(session.create_and_serve_torrent(
                &dir,
                librqbit::CreateTorrentOptions { name: Some("test"), trackers: vec![], piece_length: Some(65536) },
            ))
            .unwrap();
        let path = root.join("demo.torrent");
        fs::write(&path, torrent.as_bytes().unwrap()).unwrap();
        let publisher = Nova::open(root.join("publisher")).unwrap();
        publisher.generate_key("A", None).unwrap();
        publisher.set_extension(BITTORRENT, true).unwrap();
        let id = publisher.create_index("Catalog").unwrap().id;
        publisher.import_torrents(&id, &[path], &Map::new()).unwrap();
        let v = publisher.publish(&id, "A", None).unwrap();
        let server = publisher.serve_direct().unwrap();
        let mut walker = publisher.fetcher();
        let (directory, _) = protocol::catalog(&publisher.files, &v.id).unwrap();
        assert_eq!(directory.external_only, 0);
        assert_eq!(directory.bridged, 1);
        let mut parts = [vec![], vec![]];
        let mut payload = vec![];
        let mut middle = String::new();
        for i in 0..16 {
            let Ok(items) = crate::distributed::locate(&mut walker, directory.content.clone(), &format!("{i:x}"), true)
            else {
                continue;
            };
            for item in items {
                let k = item.key().unwrap();
                if matches!(item, protocol::Item::Block { .. }) {
                    if matches!(item, protocol::Item::Block { ordinal: 2, .. }) {
                        middle = k.clone();
                    }
                    payload.push(k.clone());
                }
                let group = match item {
                    protocol::Item::Block { ordinal, .. } => ordinal % 2,
                    _ => 1,
                };
                parts[group as usize].push(k[..16].to_owned());
            }
        }
        assert_eq!(payload.len(), 5);
        let mut servers = vec![];
        let mut peers = vec![];
        swarm::TEST_PEER.set(Some(local(session.listen_addr().unwrap().port())));
        for (i, prefixes) in parts.into_iter().enumerate() {
            let path = root.join(format!("volunteer{i}"));
            let mut n = Nova::open(&path).unwrap();
            n.set_peers(vec![local(server.port)]);
            n.fetch_light(&v.id, Some(&v.signer)).unwrap();
            let policy = Policy { budget: Some(260000), metadata: false, prefixes, ..Default::default() };
            n.set_extension(BITTORRENT, false).unwrap();
            let off = n.replicate(&v.index_id, policy.clone()).unwrap();
            assert!(off.failed > 0);
            n.set_extension(BITTORRENT, true).unwrap();
            let status = n.replicate(&v.index_id, policy.clone()).unwrap();
            assert_eq!(status.failed, 0, "{status:?}");
            assert!(!status.limited, "{status:?}");
            assert!(status.used < content.len() as u64);
            assert_eq!(status.chunks_held, policy.prefixes.len() as u64);
            assert!(!path.join(TORRENTS_DIR).exists());
            assert!(!path.join("fetched").exists());
            n.set_extension(BITTORRENT, false).unwrap();
            let s = n.serve_direct().unwrap();
            peers.push(local(s.port));
            servers.push(s);
        }
        swarm::TEST_PEER.set(None);
        rt.block_on(seed.stop());
        // From here on only Nova peers may help.
        let nova_only = |name: &str| {
            let node = Nova::open(root.join(name)).unwrap();
            node.set_extension(BITTORRENT, false).unwrap();
            node
        };
        let mut meta = nova_only("meta");
        meta.set_peers(vec![local(server.port)]);
        meta.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let status = meta.replicate(&v.index_id, Policy { content: false, ..Default::default() }).unwrap();
        assert_eq!(status.metadata_held, 1);
        let s = meta.serve_direct().unwrap();
        peers.push(local(s.port));
        servers.push(s);
        let mut fields = publisher.file(&id, 1).unwrap().file.fields;
        fields.insert("rating".into(), 42.into());
        fields.insert("piece_length".into(), 1.into()); // untrusted, editable
        publisher.set_fields(&id, 1, fields).unwrap();
        let next = publisher.publish(&id, "A", None).unwrap();
        assert_eq!(protocol::catalog(&publisher.files, &next.id).unwrap().0.content, directory.content);
        drop(server);
        drop(publisher);
        let mut reader = nova_only("reader");
        reader.set_peers(peers.clone());
        let status = reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        assert!(matches!(status, crate::FetchOutcome::Done { .. }));
        let mirror = reader.replicate(&v.index_id, Policy { budget: None, ..Default::default() }).unwrap();
        assert_eq!(mirror.failed, 0, "{mirror:?}");
        assert_eq!(mirror.chunks_held, 8);
        let tampered = root.join("volunteer0").join("replicas").join(&v.index_id).join(format!("p{middle}"));
        let original = fs::read(&tampered).unwrap();
        fs::write(&tampered, vec![0u8; original.len()]).unwrap();
        let restart = root.join("restart");
        let mut interrupted = nova_only("restart");
        interrupted.set_peers(peers.clone());
        interrupted.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let chosen = interrupted.file(&v.index_id, 1).unwrap();
        let main = ["main.bin".to_string()];
        let dest = root.join("resume");
        let err = interrupted.download(&chosen, &main, Some(&dest), |_| {}).unwrap_err();
        assert!(err.contains("piece 2"), "{err}");
        assert!(!dest.join("test/main.bin").exists());
        drop(interrupted);
        let mirror_server = reader.serve_direct().unwrap();
        let mut resumed = Nova::open(&restart).unwrap();
        peers.push(local(mirror_server.port));
        resumed.set_peers(peers);
        let saved = resumed.download(&chosen, &main, Some(&dest), |_| {}).unwrap();
        assert_eq!(saved, [dest.join("test").join("main.bin")]);
        assert_eq!(fs::read(&saved[0]).unwrap(), content);
        drop(servers);
        drop(mirror_server);
        reader.set_peers(vec![]);
        reader.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
        // It reads its own copies without asking anyone.
        let nobody = std::net::TcpListener::bind(local(0)).unwrap();
        nobody.set_nonblocking(true).unwrap();
        reader.set_peers(vec![nobody.local_addr().unwrap()]);
        let hit = reader.file(&v.index_id, 1).unwrap();
        let member = reader.folder_files(&hit).unwrap().into_iter().find(|f| f.path == "main.bin").unwrap();
        let preview = reader.contents(&hit, Some(&member)).unwrap();
        assert!(preview.read(0, content.len() as u64).unwrap() == content);
        let cancel = crate::DownloadCancel::new();
        let mut completed = vec![];
        let result = reader.download_cancellable(
            &hit,
            &[],
            Some(&root.join("cancelled")),
            &cancel,
            |p| assert_eq!(p.position, 1),
            |_, path| {
                completed.push(path.to_owned());
                cancel.cancel();
            },
        );
        assert_eq!(result.unwrap_err(), crate::DOWNLOAD_CANCELLED);
        assert_eq!(completed.len(), 1);
        assert!(completed[0].is_file());
        let files = reader.folder_files(&hit).unwrap();
        let members: Vec<_> =
            files.iter().map(|f| crate::Hit { file: hit.file.member(f), ..hit.clone() }).chain([hit.clone()]).collect();
        // Files come in path order. An unfinished folder is not marked saved.
        assert_eq!(reader.download_paths(&members).unwrap(), [Some(completed[0].clone()), None, None]);
        let rest = reader.download(&hit, &[], Some(&root.join("cancelled")), |p| assert_eq!(p.position, 2)).unwrap();
        assert_eq!(rest[0], completed[0]);
        assert_eq!(reader.download_paths(&members).unwrap()[2], Some(root.join("cancelled/test")));
        let paths = reader.download(&hit, &[], Some(&root.join("out")), |_| {}).unwrap();
        assert_eq!(paths.len(), 2);
        for p in paths {
            assert_eq!(fs::read(&p).unwrap(), fs::read(dir.join(p.file_name().unwrap())).unwrap());
        }
        assert!(!reader.directory().join(TORRENTS_DIR).exists());
        assert!(nobody.accept().is_err(), "a peer was asked");
        reader.remove_replication(&v.index_id).unwrap();
        let pins = reader.serve_direct().unwrap();
        let mut copy = nova_only("copy");
        copy.set_peers(vec![local(pins.port)]);
        let copied = copy.download(&chosen, &main, Some(&root.join("from-pins")), |_| {}).unwrap();
        assert_eq!(fs::read(&copied[0]).unwrap(), content);
    }
}

#[cfg(test)]
mod seeding_tests;
#[cfg(test)]
mod v2_tests;
