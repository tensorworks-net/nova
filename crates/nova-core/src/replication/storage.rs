use super::*;
use crate::extensions;
use std::io::{self, Write};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservationLocation {
    pub path: PathBuf,
    pub limit: Option<u64>,
}

pub struct PreservationUsage {
    pub location: PreservationLocation,
    pub used: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Store {
    #[serde(flatten)]
    location: PreservationLocation,
    // An absent mount must never redirect writes to the system disk.
    token: Option<u64>,
}

pub(super) struct Drive {
    store: Store,
    pub root: PathBuf,
    pub used: u64,
}
fn default_path(base: &Path) -> Result<PathBuf, String> {
    std::path::absolute(base.join("replicas")).map_err(err)
}
impl Drive {
    fn new(store: Store) -> Self {
        let mut root = store.location.path.clone();
        if let Some(token) = store.token {
            root.push(format!("nova-preservation-{token:016x}"));
        }
        Self { store, root, used: 0 }
    }
    pub fn free(&self) -> u64 {
        self.store.location.limit.unwrap_or(u64::MAX).saturating_sub(self.used)
    }
    fn online(&self) -> bool {
        !self.root.is_symlink()
            && (self.root.is_dir() || (self.store.token.is_none() && matches!(self.root.try_exists(), Ok(false))))
    }
    fn check(&self) -> Result<(), String> {
        if !self.online() {
            return Err(format!(
                "Reconnect the preservation drive at {} before changing stored data.",
                self.store.location.path.display()
            ));
        }
        Ok(())
    }
    pub fn directory(&self, id: &str) -> Result<PathBuf, String> {
        self.check()?;
        let path = self.root.join(id);
        // The existing root marks the mounted volume.
        match fs::create_dir(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() && !path.is_symlink() => (),
            Err(e) => return Err(format!("Cannot write to {}. {e}", path.display())),
        }
        Ok(path)
    }
}

fn load_drives(base: &Path) -> Result<Vec<Drive>, String> {
    let mut stores = extensions::load(base)?.preservation_locations;
    if stores.is_empty() {
        stores.push(Store { location: PreservationLocation { path: default_path(base)?, limit: None }, token: None });
    }
    for store in &mut stores {
        if store.token.is_none() {
            store.location.path = default_path(base)?;
        }
    }
    Ok(stores.into_iter().map(Drive::new).collect())
}

pub(super) fn drives(base: &Path) -> Result<Vec<Drive>, String> {
    let drives = load_drives(base)?;
    for drive in &drives {
        drive.check()?;
    }
    Ok(drives)
}

pub(crate) fn dataset_dirs(base: &Path, dataset: &Hash) -> Vec<PathBuf> {
    let id = hex::encode(dataset);
    read_roots(base).map(|root| root.join(&id)).filter(|dir| !dir.is_symlink()).collect()
}
fn read_roots(base: &Path) -> impl Iterator<Item = PathBuf> {
    load_drives(base).unwrap_or_default().into_iter().filter(Drive::online).map(|d| d.root)
}
pub(crate) fn object_dirs(base: &Path) -> Vec<PathBuf> {
    let dirs = stores(base);
    if dirs.is_empty() {
        return vec![];
    }
    read_roots(base)
        .flat_map(|root| dirs.iter().map(move |d| root.join(d.file_name().unwrap())))
        .filter(|dir| !dir.is_symlink())
        .collect()
}

pub(super) fn objects(
    drives: &[Drive],
    id: &str,
    mut visit: impl FnMut(usize, String, PathBuf, u64) -> Result<(), String>,
) -> Result<(), String> {
    for (i, drive) in drives.iter().enumerate() {
        let dir = drive.root.join(id);
        if dir.is_symlink() {
            return Err("Symlink in preservation storage".into());
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(err(e)),
        };
        for e in entries {
            let e = e.map_err(err)?;
            let key = e.file_name().to_string_lossy().into_owned();
            if is_object(&key) {
                let path = e.path();
                let size = match allocated(&path) {
                    // Another process can release objects while this one counts them.
                    Err(_) if path.symlink_metadata().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => continue,
                    size => size?,
                };
                visit(i, key, path, size)?;
            }
        }
    }
    Ok(())
}

pub(super) fn place(
    drives: &mut [Drive],
    id: &str,
    key: &str,
    bytes: &[u8],
    budget: u64,
    moving: bool,
) -> Result<Option<(usize, u64)>, String> {
    let estimate = rounded(bytes.len() as u64);
    let mut order: Vec<_> = (0..drives.len()).filter(|&i| drives[i].free() >= estimate).collect();
    order.sort_by_key(|&i| drives[i].used);
    let mut failure = None;
    for i in order {
        let drive = &mut drives[i];
        let write = || -> Result<Option<u64>, String> {
            let dir = drive.directory(id)?;
            // tempfile calls MoveFileExW directly. Use an extended path for both
            // names because the private realm, dataset and object IDs can exceed MAX_PATH.
            #[cfg(windows)]
            let dir = dir.canonicalize().map_err(err)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(err)?;
            tmp.write_all(bytes).map_err(err)?;
            if moving {
                tmp.as_file().sync_all().map_err(err)?;
                if fs::read(tmp.path()).map_err(err)? != bytes {
                    return Err("Could not verify the new preservation copy".into());
                }
            }
            let size = allocated(tmp.path())?;
            if size > budget.min(drive.free()) {
                return Ok(None);
            }
            tmp.persist_noclobber(dir.join(key)).map_err(err)?;
            Ok(Some(size))
        };
        match write() {
            Ok(Some(size)) => {
                drive.used += size;
                return Ok(Some((i, size)));
            }
            Ok(None) => (),
            Err(e) => failure = Some(format!("Cannot store objects in {}. {e}", drive.root.display())),
        }
    }
    failure.map_or(Ok(None), Err)
}

#[cfg(all(test, windows))]
#[test]
fn replica_objects_can_cross_the_windows_path_limit() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile".repeat(20));
    let root = profile.join("replicas");
    fs::create_dir_all(&root).unwrap();
    let id = "a".repeat(64);
    let key = "b".repeat(64);
    let mut drives = drives(&profile).unwrap();
    let placed = place(&mut drives, &id, &key, b"test", u64::MAX, false).unwrap();
    assert!(placed.is_some());
    assert_eq!(fs::read(root.join(id).join(key)).unwrap(), b"test");
}

impl Nova {
    pub fn preservation_usage(&self) -> Result<Vec<PreservationUsage>, String> {
        let drives = load_drives(&self.dir)?;
        let mut usage: Vec<_> = drives
            .iter()
            .map(|d| PreservationUsage { location: d.store.location.clone(), used: d.online().then_some(0) })
            .collect();
        let dirs = stores(&self.dir);
        for (drive, item) in drives.iter().zip(&mut usage) {
            let Some(used) = &mut item.used else { continue };
            let mut seen = HashSet::new();
            for dir in &dirs {
                let id = dir.file_name().unwrap().to_str().unwrap();
                objects(std::slice::from_ref(drive), id, |_, key, _, size| {
                    if seen.insert(key) {
                        *used += size;
                    }
                    Ok(())
                })?;
            }
        }
        let builtin = drives.iter().position(|d| d.store.token.is_none());
        if let Some(used) = builtin.and_then(|i| usage[i].used.as_mut()) {
            *used += elsewhere(&self.dir)?;
        }
        Ok(usage)
    }
    pub fn set_preservation_locations(&self, locations: &[PreservationLocation]) -> Result<(), String> {
        configure(&self.dir, locations, &[], |stores| {
            let _lock = crate::write_lock(&self.dir)?;
            let mut settings = extensions::load(&self.dir)?;
            settings.preservation_locations = stores;
            extensions::save(&self.dir, &settings)
        })
    }
}

struct Relocation {
    from: usize,
    size: u64,
    key: String,
    datasets: Vec<String>,
}

// Keep the old layout until the replacement is committed.
#[derive(Default)]
struct Pending {
    files: Vec<PathBuf>,
    roots: Vec<tempfile::TempDir>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        for p in self.files.iter().rev() {
            let _ = fs::remove_file(p);
        }
    }
}

pub(crate) fn configure(
    base: &Path,
    locations: &[PreservationLocation],
    forget_offline: &[PathBuf],
    commit: impl FnOnce(Vec<Store>) -> Result<(), String>,
) -> Result<(), String> {
    if locations.is_empty() {
        return Err("Keep at least one preservation location.".into());
    }
    let _lock = lock(base)?;
    let mut current = load_drives(base)?;
    current.retain(|d| {
        d.online()
            || !forget_offline.contains(&d.store.location.path)
            || locations.iter().any(|x| x.path == d.store.location.path)
    });
    for drive in &current {
        drive.check()?;
    }
    let profile = default_path(base)?;
    fs::create_dir_all(&profile).map_err(err)?;
    let builtin = profile.canonicalize().map_err(err)?;
    let mut unique = HashSet::new();
    let mut next = Vec::new();
    let mut pending = Pending::default();
    for location in locations {
        let path = &location.path;
        if !path.is_absolute() || path.to_str().is_none() || path.to_string_lossy().contains(char::is_control) {
            return Err("Choose a preservation folder or enter a full Unicode path.".into());
        }
        fs::create_dir_all(path).map_err(err)?;
        let canonical = path.canonicalize().map_err(err)?;
        if !unique.insert(canonical.clone()) {
            return Err(format!("{} is already a preservation location.", path.display()));
        }
        let token = if canonical == builtin {
            None
        } else if let Some(old) = current.iter().find(|d| d.store.location.path == *path) {
            old.store.token
        } else {
            if canonical.starts_with(&builtin)
                || current.iter().any(|d| d.root.canonicalize().is_ok_and(|r| canonical.starts_with(r)))
            {
                return Err("Choose a folder outside Nova’s managed preservation data.".into());
            }
            Some(rand::random())
        };
        let mut location = location.clone();
        if token.is_none() {
            location.path = profile.clone();
        }
        let drive = Drive::new(Store { location, token });
        if token.is_some() && !current.iter().any(|d| d.root == drive.root) {
            let root = tempfile::Builder::new()
                .prefix(drive.root.file_name().unwrap())
                .rand_bytes(0)
                .tempdir_in(path)
                .map_err(err)?;
            pending.roots.push(root);
        }
        tempfile::NamedTempFile::new_in(&drive.root).map_err(err)?;
        next.push(drive);
    }
    relocate(base, &current, &mut next, pending, commit)?;
    for dir in stores(base) {
        if let Ok(mut status) = load(&dir) {
            if status.limited || !forget_offline.is_empty() {
                status.checked_at = 0;
                let _ = save(&dir.join("policy.json"), &status);
            }
        }
    }
    Ok(())
}

fn relocate(
    base: &Path,
    old: &[Drive],
    next: &mut [Drive],
    mut pending: Pending,
    commit: impl FnOnce(Vec<Store>) -> Result<(), String>,
) -> Result<(), String> {
    let destinations: Vec<_> = old.iter().map(|d| next.iter().position(|n| n.root == d.root)).collect();
    let mut moves: Vec<Relocation> = vec![];
    let mut seen = HashMap::<String, (usize, Option<usize>)>::new();
    for dir in stores(base) {
        let id = dir.file_name().unwrap().to_str().unwrap();
        objects(old, id, |i, key, _, size| {
            if let Some(&(drive, index)) = seen.get(&key) {
                if drive != i {
                    return Err("Duplicate objects on different preservation drives.".into());
                }
                if let Some(j) = index {
                    moves[j].datasets.push(id.to_owned());
                }
            } else if let Some(j) = destinations[i].filter(|&j| next[j].free() >= size) {
                next[j].used += size;
                seen.insert(key, (i, None));
            } else {
                seen.insert(key.clone(), (i, Some(moves.len())));
                moves.push(Relocation { from: i, key, size, datasets: vec![id.to_owned()] });
            }
            Ok(())
        })?;
    }
    drop(seen);
    moves.sort_by_key(|m| std::cmp::Reverse(m.size));
    for m in &moves {
        let (first, rest) = m.datasets.split_first().unwrap();
        let src = old[m.from].root.join(first).join(&m.key);
        if src.metadata().map_err(err)?.len() > protocol::MAX_BLOCK.max(crate::files::MAX_ENCODED as u64 + 8) {
            return Err("Oversized preservation object.".into());
        }
        let bytes = fs::read(src).map_err(err)?;
        let (i, _) = place(next, first, &m.key, &bytes, u64::MAX, true)?
            .ok_or("Existing preservation objects won’t fit. Increase a folder limit or add another drive.")?;
        let dst = next[i].root.join(first).join(&m.key);
        pending.files.push(dst.clone());
        for id in rest {
            let link = next[i].directory(id)?.join(&m.key);
            fs::hard_link(&dst, &link).map_err(err)?;
            pending.files.push(link);
        }
    }
    for drive in next.iter() {
        drive.check()?;
    }
    commit(next.iter().map(|d| d.store.clone()).collect())?;
    pending.files.clear();
    for root in pending.roots.drain(..) {
        let _ = root.keep();
    }
    for m in moves {
        for id in m.datasets {
            let dir = old[m.from].root.join(id);
            fs::remove_file(dir.join(&m.key))
                .map_err(|e| format!("Locations saved, but could not remove an old copy. {e}"))?;
            let _ = fs::remove_dir(dir);
        }
    }
    for (d, dest) in old.iter().zip(destinations) {
        if dest.is_none() && d.store.token.is_some() {
            let _ = fs::remove_dir(&d.root);
        }
    }
    Ok(())
}
