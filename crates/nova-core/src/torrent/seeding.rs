//! Keeps seeding what was downloaded, for as long as Nova runs and the settings allow it.
use super::{
    ledger,
    pieces::Layout,
    seeder::{Seeder, Seeding},
    Bridge, TORRENTS_DIR,
};
use crate::{
    bencode,
    entry::{Source, TorrentSource},
    extensions,
    files::{FileStore, Hash},
    index,
    protocol::{err, hash},
    FileEntry, Hit, Nova, BITTORRENT,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

const LOOK: Duration = Duration::from_secs(1);
/// Files can disappear without a change of settings or downloads.
const CHECK: Duration = Duration::from_secs(60);

/// Ports for BitTorrent peers. The one after it is used too.
pub const TORRENT_PORTS: std::ops::RangeInclusive<u16> = 1024..=65534;

/// A torrent to seed.
#[derive(Debug, serde::Serialize)]
pub struct Seeded {
    pub infohash: String,
    pub name: String,
    pub files: usize,
    #[serde(flatten)]
    pub activity: crate::TorrentStatus,
    pub size: u64,
}

/// The seeder and what it was set up from.
pub(crate) struct Active {
    seeder: Seeder,
    port: u16,
    ledger: Option<[Option<(SystemTime, u64)>; 2]>,
    busy: Vec<Vec<u8>>,
    checked: Instant,
    /// When a changed ledger may be read again. One with many files takes a while.
    next: Instant,
    /// Only one program at a time seeds for a profile.
    _lock: fs::File,
}

#[cfg(test)]
impl Active {
    pub fn port(&self) -> u16 {
        self.seeder.port()
    }
}

impl Nova {
    /// Seed in the background until this node is dropped.
    pub fn keep_seeding(&self) {
        if let Err(e) = self.start_seeding(Default::default(), Default::default()) {
            eprintln!("Seeding: {e}");
        }
    }

    pub(crate) fn start_seeding(
        &self,
        stop: crate::DownloadCancel,
        retrying: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let (bridge, runtime) = (Arc::downgrade(&self.bridge), Arc::downgrade(&self.runtime));
        let files = self.public.clone();
        let network = self.network.as_ref().map(|n| Arc::downgrade(&n._server.slots));
        // Checking legacy outputs can take a long time. Do not hold up seeding.
        if files.base().join("transfers.sqlite").exists() {
            let (owner, store) = (bridge.clone(), files.clone());
            let _ = std::thread::Builder::new()
                .name("nova-storage".into())
                .spawn(move || retire_download_copies(&owner, &store));
        }
        let work = move || {
            let mut last = Instant::now();
            tidy(&bridge, &files);
            while !stop.is_cancelled() {
                let Some(healthy) = tend(&bridge, &runtime, &files) else { break };
                retrying.store(!healthy, std::sync::atomic::Ordering::Relaxed);
                if last.elapsed() >= Duration::from_secs(5) {
                    if let Some(slots) = network.as_ref().and_then(Weak::upgrade) {
                        slots.checkpoint();
                    }
                    last = Instant::now();
                }
                std::thread::park_timeout(LOOK);
            }
        };
        std::thread::Builder::new().name("nova-seeding".into()).spawn(work)
    }

    /// What this program seeds now.
    pub fn seeding(&self) -> Vec<Seeding> {
        self.bridge.seeder.lock().unwrap().as_ref().map(|active| active.seeder.status()).unwrap_or_default()
    }

    /// Whether each of these entries is a torrent that Nova seeds, or a part of it. None are while the bridge is off.
    pub fn are_seeded(&self, hits: &[Hit]) -> Result<Vec<bool>, String> {
        let find = |hit: &Hit| Source::from_json(hit.file.source.as_ref()?).ok()?.torrent().cloned();
        let torrents: Vec<_> = hits.iter().map(find).collect();
        if !torrents.iter().any(Option::is_some) || !extensions::is_enabled(&self.profile, BITTORRENT) {
            return Ok(vec![false; hits.len()]);
        }
        ledger::are_seeded(&self.profile, &torrents)
    }

    /// All torrents that this device has files of for seeding, whether or not it is on.
    pub fn seeded(&self) -> Result<Vec<Seeded>, String> {
        let describe = |s: ledger::Seed| {
            let info = self.public.get(&hash(&s.source.info_root)?).map_err(err)?;
            let name = info.and_then(|info| Layout::parse(&info, &s.source).ok()).map(|layout| layout.name);
            let size = s.files.values().map(|(_, size)| size).sum();
            Ok(Seeded {
                activity: self.activity(&s.source, size, size)?,
                infohash: hex::encode(&s.source.infohash),
                name: name.unwrap_or_default(),
                files: s.files.len(),
                size,
            })
        };
        ledger::seeds(&self.profile)?.into_iter().map(describe).collect()
    }

    /// Stop seeding an entry and delete Nova's own copies of its files, unless something else needs them. The
    /// downloaded files stay. Returns how many bytes that freed.
    pub fn stop_seeding(&self, hit: &Hit) -> Result<u64, String> {
        let source = hit.file.source.as_ref().ok_or("This entry is not a torrent.")?;
        let source = Source::from_json(source)?;
        let t = source.torrent().ok_or("This entry is not a torrent.")?;
        self.stop_seeding_torrent(&hex::encode(&t.infohash), t.file.filter(|_| hit.file.path.is_some()))
    }

    /// The same for a torrent by its infohash in hexadecimal, or for one of its files.
    pub fn stop_seeding_torrent(&self, infohash: &str, file: Option<u64>) -> Result<u64, String> {
        let key = hex::decode(infohash).map_err(err)?;
        self.withdraw_seed(&key, file.as_ref().map(std::slice::from_ref))
    }

    pub(crate) fn withdraw_seed(&self, key: &[u8], selection: Option<&[u64]>) -> Result<u64, String> {
        let mut slot = self.bridge.seeder.lock().unwrap();
        let released = release_seed(&self.public, key, selection);
        if let Some(active) = slot.as_mut() {
            active.seeder.withdraw(key);
            active.next = Instant::now();
            active.ledger = None;
        }
        released
    }

    /// Only retire seeds that would lose their last listing in our own indexes.
    pub(crate) fn unlisted_seeds(&self, path: &Path, file: Option<u64>) -> Result<HashSet<Vec<u8>>, String> {
        let mut removed = HashSet::new();
        if self.dir != self.profile || !ledger::path(&self.profile).is_file() {
            return Ok(removed);
        }
        index::visit_torrents(path, file, |_, hash| {
            removed.insert(hash.to_vec());
        })?;
        if removed.is_empty() {
            return Ok(removed);
        }
        let mut active = ledger::active(&self.profile, removed)?;
        for (_, other) in index::local_indexes(&self.profile) {
            if active.is_empty() {
                break;
            }
            if other == path && file.is_none() {
                continue;
            }
            index::visit_torrents(&other, None, |id, hash| {
                if other != path || file != Some(id) {
                    active.remove(hash);
                }
            })?;
        }
        Ok(active)
    }

    /// Where BitTorrent peers can connect.
    pub fn torrent_port(&self) -> Result<u16, String> {
        super::port(&self.profile)
    }

    pub fn set_torrent_port(&self, port: u16) -> Result<(), String> {
        if !TORRENT_PORTS.contains(&port) {
            return Err("Choose a port from 1024 to 65534.".into());
        }
        let _lock = crate::write_lock(&self.profile)?;
        let mut settings = extensions::load(&self.profile)?;
        settings.torrent_port = Some(port);
        extensions::save(&self.profile, &settings)
    }

    /// The stored copy of a file that came from a torrent, as its entry has no hash of the whole file.
    pub(crate) fn torrent_copy(&self, file: &FileEntry) -> Option<Hash> {
        let source = Source::from_json(file.source.as_ref()?).ok()?;
        let t = source.torrent()?;
        let (root, size) = *ledger::held(&self.profile, &t.infohash, t.file).get(&t.file?)?;
        (size == file.size && self.public.size(&root).ok()? == Some(size)).then_some(root)
    }
}

pub(super) fn release_seed(store: &FileStore, key: &[u8], selection: Option<&[u64]>) -> Result<u64, String> {
    let base = store.base();
    let files = ledger::release(base, key, selection)?;
    if !files.is_empty() && ledger::seed_size(base, key)? == 0 {
        super::activity::forget(base, key)?
    }
    if files.is_empty() {
        return Ok(0);
    }
    let mut unused = ledger::unused(base, &files)?;
    // Readers of your own indexes get the files from this device.
    for (_, path) in index::local_indexes(base) {
        if !unused.is_empty() {
            let listed = index::lists(&path, store, &unused)?;
            unused.retain(|root| !listed.contains(root));
        }
    }
    let sizes: HashMap<_, _> = files.into_iter().filter(|(root, _)| unused.contains(root)).collect();
    Ok(sizes.into_iter().filter(|(root, _)| store.remove(root)).map(|(_, size)| size).sum())
}

/// Bring what is seeded in line with the settings and downloads. None once the node is gone.
fn tend(bridge: &Weak<Bridge>, runtime: &Weak<OnceLock<tokio::runtime::Runtime>>, files: &FileStore) -> Option<bool> {
    let (bridge, runtime) = (bridge.upgrade()?, runtime.upgrade()?);
    let base = files.base();
    let mut slot = bridge.seeder.lock().unwrap();
    let ledger = ledger::stamp(base);
    let on = ledger.is_some() && extensions::is_enabled(base, BITTORRENT);
    if !on {
        *slot = None;
        return Some(true);
    }
    // Two clients for one torrent would only confuse its trackers.
    let mut busy = bridge.downloading();
    let port = match super::port(base) {
        Ok(port) => port,
        Err(e) => {
            eprintln!("Seeding: {e}");
            return Some(false);
        }
    };
    let Ok(options) = super::activity::settings(base) else {
        *slot = None;
        return Some(false);
    };
    if options.connection.binding(None).is_err() {
        *slot = None;
        return Some(false);
    }
    let downloads = bridge.queue.count(&options, &mut busy);
    slot.take_if(|a| (a.port, a.seeder.settings()) != (port, &options));
    if let Some(active) = slot.as_mut() {
        if let Err(e) = active.seeder.tick() {
            eprintln!("Seeding: {e}");
            *slot = None;
            return Some(false);
        }
        if active.busy == busy && active.next > Instant::now() {
            return Some(true);
        }
        if !options.queueing && (&active.ledger, &active.busy) == (&ledger, &busy) {
            if active.checked.elapsed() < CHECK {
                return Some(true);
            }
            active.checked = Instant::now();
            if active.seeder.is_intact() {
                return Some(true);
            }
        }
    }
    let begun = Instant::now();
    let seeds = match ledger::seeds(base) {
        Ok(seeds) => seeds,
        Err(e) => {
            eprintln!("Seeding: {e}");
            return Some(false);
        }
    };
    if seeds.is_empty() {
        *slot = None;
        return Some(true);
    }
    if runtime.get().is_none() {
        let _ = runtime.set(tokio::runtime::Runtime::new().ok()?);
    }
    let runtime = runtime.get()?;
    if slot.is_none() {
        let Some(lock) = lock(base) else { return Some(false) };
        match runtime.block_on(Seeder::start(files.clone(), port, options.connection.upnp, bridge.opts.offline)) {
            Ok(seeder) => {
                let now = Instant::now();
                let (ledger, busy) = (None, vec![]);
                *slot = Some(Active { seeder, port, ledger, busy, checked: now, next: now, _lock: lock });
            }
            Err(e) => {
                eprintln!("Seeding: {e}");
                return Some(false);
            }
        }
    }
    let active = slot.as_mut()?;
    let _entered = runtime.enter();
    active
        .seeder
        .schedule(seeds.into_iter().filter(|s| !busy.contains(&s.source.infohash.to_vec())).collect(), downloads);
    (active.ledger, active.busy) = (ledger, busy);
    active.next = Instant::now() + begun.elapsed() * 20;
    Some(true)
}

/// None while another program has it.
fn lock(base: &Path) -> Option<fs::File> {
    let dir = base.join(TORRENTS_DIR);
    let open = || {
        fs::create_dir_all(&dir)?;
        fs::File::options().create(true).truncate(false).write(true).open(dir.join("seeding.lock"))
    };
    match open() {
        Ok(file) => file.try_lock().is_ok().then_some(file),
        Err(e) => {
            eprintln!("Seeding: {e}");
            None
        }
    }
}

fn retire_download_copies(bridge: &Weak<Bridge>, files: &FileStore) {
    use rusqlite::{Connection, OpenFlags};
    let history = files.base().join("transfers.sqlite");
    let Ok(db) = Connection::open_with_flags(history, OpenFlags::SQLITE_OPEN_READ_ONLY) else { return };
    let sql = "SELECT h.path,h.size,o.digest FROM history h LEFT JOIN transfer_outputs o ON h.rowid=o.transfer
        WHERE h.path IS NOT NULL AND h.error IS NULL";
    let Ok(mut query) = db
        .prepare(sql)
        .or_else(|_| db.prepare("SELECT path,size,NULL FROM history WHERE path IS NOT NULL AND error IS NULL"))
    else {
        return;
    };
    let Ok(rows) = query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64, row.get::<_, Option<String>>(2)?))
    }) else {
        return;
    };
    // Release the database read transaction before hashing potentially large files.
    let candidates: Vec<_> = rows.flatten().collect();
    let mut legacy_sizes = None;
    for (path, size, digest) in candidates {
        if bridge.strong_count() == 0 {
            break;
        }
        let path = Path::new(&path);
        let root = match digest {
            Some(digest) => {
                let Some(hash) = crate::files::parse_hash(&digest) else { continue };
                hash
            }
            None => {
                // Before per-output digests, including for standalone torrents,
                // only hash files with a possible duplicate in the store.
                let sizes = legacy_sizes.get_or_insert_with(|| {
                    fs::read_dir(files.base().join("files"))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter_map(|entry| {
                            crate::files::parse_hash(entry.file_name().to_str()?)?;
                            Some(entry.metadata().ok()?.len())
                        })
                        .collect::<HashSet<_>>()
                });
                if !sizes.contains(&size) || !path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == size) {
                    continue;
                }
                let Ok(hash) =
                    fs::File::open(path).and_then(|file| Ok(blake3::Hasher::new().update_reader(file)?.finalize()))
                else {
                    continue;
                };
                hash.into()
            }
        };
        let _ = files.retire_copy(&root, path);
    }
}

#[cfg(test)]
#[test]
fn old_downloads_without_output_digests_are_checked_before_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let node = Nova::open(tmp.path().join("node")).unwrap();
    let db = node.history_db().unwrap();
    let (root, _) = node.files.import_bytes(b"original").unwrap();
    let path = tmp.path().join("out");
    db.execute("INSERT INTO history(path,size) VALUES (?,8)", [path.to_str().unwrap()]).unwrap();
    let bridge = Arc::downgrade(&node.bridge);
    fs::write(&path, b"modified").unwrap();
    retire_download_copies(&bridge, &node.files);
    assert!(node.files.object(&root).exists());
    fs::write(&path, b"original").unwrap();
    retire_download_copies(&bridge, &node.files);
    assert!(!node.files.object(&root).exists());
    assert_eq!(node.files.path(&root), path);
}

/// Earlier versions seeded from a second copy in the torrents folder. Delete it where the store has the same file,
/// and seed that one instead.
fn tidy(bridge: &Weak<Bridge>, files: &FileStore) {
    let Ok(folders) = fs::read_dir(files.base().join(TORRENTS_DIR)) else { return };
    for folder in folders.flatten().map(|f| f.path()) {
        let name = folder.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
        let Some(infohash) = hex::decode(&name).ok().filter(|h| h.len() == 20) else { continue };
        let Some(bridge) = bridge.upgrade() else { return };
        if let Err(e) = tidy_folder(&bridge, files, &folder, &infohash) {
            eprintln!("Torrent {name}: {e}");
        }
    }
}

fn tidy_folder(bridge: &Bridge, files: &FileStore, folder: &Path, infohash: &[u8]) -> Result<(), String> {
    let base = files.base();
    // Reading large files again at every start would take too long.
    let done = folder.join(".nova-checked");
    if done.exists() {
        return Ok(());
    }
    let Some((source, torrent)) = find(files, infohash)? else { return Ok(()) };
    let (mut copies, mut left) = (vec![], false);
    for (i, file) in torrent.files.iter().enumerate().filter(|(_, f)| !f.padding) {
        let Some(path) = super::legacy_member(folder, &file.path) else { return Ok(()) };
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || meta.len() != file.length || file.length == 0 {
            left |= meta.len() > 0;
            continue;
        }
        let read = fs::File::open(&path).and_then(|f| Ok(blake3::Hasher::new().update_reader(f)?.finalize()));
        let root: Hash = read.map_err(err)?.into();
        if files.size(&root).ok().flatten() == Some(file.length) {
            copies.push((i as u64, path, root, meta));
        } else {
            left = true;
        }
    }
    let remove = || -> Result<(), String> {
        for (i, path, root, before) in copies {
            let now = fs::symlink_metadata(&path).map_err(err)?;
            if now.len() != before.len() || now.modified().ok() != before.modified().ok() {
                return Ok(());
            }
            ledger::hold(base, &source, i, &root, before.len())?;
            fs::remove_file(&path).map_err(err)?;
        }
        if left {
            // The rest is part of a download that can go on.
            fs::write(done, b"").map_err(err)
        } else {
            fs::remove_dir_all(folder).map_err(err)
        }
    };
    bridge.while_idle(infohash, remove).unwrap_or(Ok(()))
}

/// Look for a torrent in your own indexes and the ones you follow.
fn find(files: &FileStore, infohash: &[u8]) -> Result<Option<(TorrentSource, bencode::Torrent)>, String> {
    let base = files.base();
    let own = index::local_indexes(base).into_iter().map(|(_, path)| path);
    let known = index::known_indexes(base)?.into_iter().map(|k| index::fetched_file(base, &k.version));
    for path in own.chain(known).filter(|path| path.is_file()) {
        let Some(row) = index::with_torrent(&path, &hex::encode(infohash))? else { continue };
        let source = Source::from_json(row.source.as_ref().ok_or("Missing source")?)?;
        let Some(t) = source.torrent() else { continue };
        if let Some(info) = files.get(&hash(&t.info_root)?).map_err(err)? {
            return Ok(Some((t.clone(), bencode::parse_info(&info)?)));
        }
    }
    Ok(None)
}
