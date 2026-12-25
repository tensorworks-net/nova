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
    FileEntry, Hit, Nova, BITTORRENT, FORWARD, SEED,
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
    pub size: u64,
}

/// The seeder and what it was set up from.
pub(crate) struct Active {
    seeder: Seeder,
    port: u16,
    forward: bool,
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
        let (bridge, runtime) = (Arc::downgrade(&self.bridge), Arc::downgrade(&self.runtime));
        let files = self.public.clone();
        let work = move || {
            tidy(&bridge, &files);
            while tend(&bridge, &runtime, &files).is_some() {
                std::thread::sleep(LOOK);
            }
        };
        if let Err(e) = std::thread::Builder::new().name("nova-seeding".into()).spawn(work) {
            eprintln!("Seeding: {e}");
        }
    }

    /// What this program seeds now.
    pub fn seeding(&self) -> Vec<Seeding> {
        self.bridge.seeder.lock().unwrap().as_ref().map(|active| active.seeder.status()).unwrap_or_default()
    }

    /// Whether each of these entries is a torrent that Nova seeds, or a part of it. None are while seeding is off.
    pub fn are_seeded(&self, hits: &[Hit]) -> Result<Vec<bool>, String> {
        let find = |hit: &Hit| Source::from_json(hit.file.source.as_ref()?).ok()?.torrent().cloned();
        let torrents: Vec<_> = hits.iter().map(find).collect();
        let on = torrents.iter().any(Option::is_some)
            && extensions::is_enabled(&self.profile, BITTORRENT)
            && extensions::option(&self.profile, BITTORRENT, SEED);
        if !on {
            return Ok(vec![false; hits.len()]);
        }
        ledger::are_seeded(&self.profile, &torrents)
    }

    /// All torrents that this device has files of for seeding, whether or not it is on.
    pub fn seeded(&self) -> Result<Vec<Seeded>, String> {
        let describe = |s: ledger::Seed| {
            let info = self.public.get(&hash(&s.source.info_root)?).map_err(err)?;
            let name = info.and_then(|info| Layout::parse(&info, &s.source).ok()).map(|layout| layout.name);
            Ok(Seeded {
                infohash: hex::encode(&s.source.infohash),
                name: name.unwrap_or_default(),
                files: s.files.len(),
                size: s.files.values().map(|(_, size)| size).sum(),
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
        let files = ledger::release(&self.profile, &hex::decode(infohash).map_err(err)?, file)?;
        let mut unused = HashSet::new();
        for (root, _) in &files {
            if !ledger::uses(&self.profile, root)? {
                unused.insert(*root);
            }
        }
        // Readers of your own indexes get the files from this device.
        for (_, path) in index::local_indexes(&self.profile) {
            if !unused.is_empty() {
                let listed = index::lists(&path, &self.public, &unused)?;
                unused.retain(|root| !listed.contains(root));
            }
        }
        let sizes: HashMap<_, _> = files.into_iter().filter(|(root, _)| unused.contains(root)).collect();
        Ok(sizes.into_iter().filter(|(root, _)| self.public.remove(root)).map(|(_, size)| size).sum())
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

/// Bring what is seeded in line with the settings and downloads. None once the node is gone.
fn tend(bridge: &Weak<Bridge>, runtime: &Weak<OnceLock<tokio::runtime::Runtime>>, files: &FileStore) -> Option<()> {
    let (bridge, runtime) = (bridge.upgrade()?, runtime.upgrade()?);
    let base = files.base();
    let mut slot = bridge.seeder.lock().unwrap();
    let ledger = ledger::stamp(base);
    let on = ledger.is_some() && extensions::is_enabled(base, BITTORRENT) && extensions::option(base, BITTORRENT, SEED);
    if !on {
        *slot = None;
        return Some(());
    }
    // Two clients for one torrent would only confuse its trackers.
    let busy = bridge.downloading();
    let forward = extensions::option(base, BITTORRENT, FORWARD);
    let port = match super::port(base) {
        Ok(port) => port,
        Err(e) => {
            eprintln!("Seeding: {e}");
            return Some(());
        }
    };
    slot.take_if(|a| (a.port, a.forward) != (port, forward));
    if let Some(active) = slot.as_mut() {
        if active.busy == busy && active.next > Instant::now() {
            return Some(());
        }
        if (&active.ledger, &active.busy) == (&ledger, &busy) {
            if active.checked.elapsed() < CHECK {
                return Some(());
            }
            active.checked = Instant::now();
            if active.seeder.is_intact() {
                return Some(());
            }
        }
    }
    let begun = Instant::now();
    let seeds = match ledger::seeds(base) {
        Ok(seeds) => seeds,
        Err(e) => {
            eprintln!("Seeding: {e}");
            return Some(());
        }
    };
    if seeds.is_empty() {
        *slot = None;
        return Some(());
    }
    if runtime.get().is_none() {
        let _ = runtime.set(tokio::runtime::Runtime::new().ok()?);
    }
    let runtime = runtime.get()?;
    if slot.is_none() {
        let Some(lock) = lock(base) else { return Some(()) };
        match runtime.block_on(Seeder::start(files.clone(), port, forward, bridge.opts.offline)) {
            Ok(seeder) => {
                let now = Instant::now();
                let (ledger, busy) = (None, vec![]);
                *slot = Some(Active { seeder, port, forward, ledger, busy, checked: now, next: now, _lock: lock });
            }
            Err(e) => {
                eprintln!("Seeding: {e}");
                return Some(());
            }
        }
    }
    let active = slot.as_mut()?;
    let _entered = runtime.enter();
    active.seeder.set(seeds.into_iter().filter(|s| !busy.contains(&s.source.infohash.to_vec())).collect());
    (active.ledger, active.busy) = (ledger, busy);
    active.next = Instant::now() + begun.elapsed() * 20;
    Some(())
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
        let path = file.path.split('/').fold(folder.to_path_buf(), |path, part| path.join(part));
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
    let seed = extensions::option(base, BITTORRENT, SEED);
    let remove = || -> Result<(), String> {
        for (i, path, root, before) in copies {
            let now = fs::symlink_metadata(&path).map_err(err)?;
            if now.len() != before.len() || now.modified().ok() != before.modified().ok() {
                return Ok(());
            }
            ledger::hold(base, &source, i, &root, before.len(), seed)?;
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
