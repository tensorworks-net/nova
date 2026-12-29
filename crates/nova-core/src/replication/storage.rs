use super::*;
use crate::extensions;
use crate::moving::Moving;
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

#[derive(Clone)]
pub(super) struct Drive {
    mount: Option<PathBuf>,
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
        Self { store, root, used: 0, mount: None }
    }
    pub fn free(&self) -> u64 {
        self.store.location.limit.unwrap_or(u64::MAX).saturating_sub(self.used)
    }
    fn scoped(mut self, base: &Path) -> Self {
        if crate::access::profile(base) != base {
            if self.store.token.is_some() {
                self.mount = Some(self.root.clone());
                self.root.push(format!("realm-{}", base.file_name().unwrap().to_string_lossy()));
            } else {
                self.root = base.join("replicas");
            }
        }
        self
    }
    fn online(&self) -> bool {
        if let Some(mount) = &self.mount {
            if mount.is_symlink() || !mount.is_dir() {
                return false;
            }
        }
        !self.root.is_symlink()
            && (self.root.is_dir()
                || ((self.store.token.is_none() || self.mount.is_some())
                    && matches!(self.root.try_exists(), Ok(false))))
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
        if self.mount.is_some() && !self.root.exists() {
            match fs::create_dir(&self.root) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self.check()?,
                Err(e) => return Err(err(e)),
            }
        }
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
    let profile = crate::access::profile(base);
    let mut stores = extensions::load(profile)?.preservation_locations;
    if stores.is_empty() {
        stores.push(Store { location: PreservationLocation { path: default_path(base)?, limit: None }, token: None });
    }
    for store in &mut stores {
        if store.token.is_none() {
            store.location.path = default_path(base)?;
        }
    }
    let drives = stores.into_iter().map(Drive::new).collect::<Vec<_>>();
    Ok(for_scope(&drives, base, true))
}

// Older private indexes always preserved inside their profile. Keep those
// objects readable until relocation, but never allocate new ones there.
fn for_scope(drives: &[Drive], base: &Path, legacy: bool) -> Vec<Drive> {
    let mut result: Vec<_> = drives.iter().cloned().map(|d| d.scoped(base)).collect();
    if legacy && base != crate::access::profile(base) && result.iter().all(|d| d.store.token.is_some()) {
        result.push(Drive::new(Store {
            location: PreservationLocation { path: base.join("replicas"), limit: Some(0) },
            token: None,
        }));
    }
    result
}

pub(super) fn charge_other_scopes(base: &Path, drives: &mut [Drive]) -> Result<(), String> {
    for other in crate::access::bases(base).into_iter().filter(|b| b != base) {
        let scoped = load_drives(&other)?;
        let mut seen = HashSet::new();
        for dir in stores(&other) {
            let id = dir.file_name().unwrap().to_str().unwrap();
            objects(&scoped, id, |i, key, _, size| {
                if let Some(drive) = drives.get_mut(i).filter(|_| seen.insert(key)) {
                    drive.used += size;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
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
    // Pin the default on first use, so changing Downloads later cannot silently
    // strand replicas. Existing pools move only through the relocation workflow.
    pub(super) fn initial_preservation(&self) -> Result<Option<PreservationLocation>, String> {
        let settings = extensions::load(&self.profile)?;
        if !settings.preservation_locations.is_empty()
            || crate::access::bases(&self.profile).iter().any(|b| !stores(b).is_empty())
        {
            return Ok(None);
        }
        let system = crate::profile::root().is_ok_and(|root| self.profile.starts_with(root));
        Ok((system || settings.download_folder.is_some()).then(|| PreservationLocation {
            path: settings.download_folder.unwrap_or_else(|| self.default_downloads_dir()),
            limit: None,
        }))
    }

    pub fn preservation_usage(&self) -> Result<Vec<PreservationUsage>, String> {
        if let Some(location) = self.initial_preservation()? {
            return Ok(vec![PreservationUsage { location, used: Some(0) }]);
        }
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
        let mut charged = drives;
        charge_other_scopes(&self.dir, &mut charged)?;
        for (item, drive) in usage.iter_mut().zip(charged) {
            if let Some(n) = &mut item.used {
                *n += drive.used;
            }
        }
        Ok(usage)
    }
    pub fn set_preservation_locations(&self, locations: &[PreservationLocation]) -> Result<(), String> {
        self.move_preservation(locations, &[], &crate::DownloadCancel::new(), &mut |_, _| {})
    }

    /// Change the locations and move what is preserved to them, reporting how many bytes moved out of how many.
    /// Nothing is reported if all of it can stay. Once cancelled, the old locations keep everything.
    pub fn move_preservation(
        &self,
        locations: &[PreservationLocation],
        forget_offline: &[PathBuf],
        cancel: &crate::DownloadCancel,
        report: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        configure(&self.dir, locations, forget_offline, &mut Moving::new(cancel, report), |stores| {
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
    moving: &mut Moving,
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
    relocate(base, &current, &mut next, pending, moving, commit)?;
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
    moving: &mut Moving,
    commit: impl FnOnce(Vec<Store>) -> Result<(), String>,
) -> Result<(), String> {
    let mut obsolete = vec![];
    // Count everything first, in the same order, as each scope takes room from those after it.
    let mut room = next.to_vec();
    for scope in crate::access::bases(base) {
        let mut to = for_scope(&room, &scope, false);
        for m in relocations(&scope, &for_scope(old, &scope, true), &mut to)? {
            moving.expect(m.size);
            if let Some(drive) = to.iter_mut().filter(|d| d.free() >= m.size).min_by_key(|d| d.used) {
                drive.used += m.size;
            }
        }
        charge(&mut room, to);
    }
    for scope in crate::access::bases(base) {
        let from = for_scope(old, &scope, true);
        let mut to = for_scope(next, &scope, false);
        stage_scope(&scope, &from, &mut to, &mut pending, &mut obsolete, moving)?;
        charge(next, to);
    }
    for drive in next.iter() {
        drive.check()?;
    }
    moving.check().map_err(err)?;
    commit(next.iter().map(|d| d.store.clone()).collect())?;
    pending.files.clear();
    for root in pending.roots.drain(..) {
        let _ = root.keep();
    }
    for path in obsolete {
        fs::remove_file(&path).map_err(|e| format!("Locations saved, but could not remove an old copy. {e}"))?;
        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
    for d in old {
        if d.store.token.is_some() && !next.iter().any(|n| n.root == d.root) {
            for scope in crate::access::bases(base).into_iter().filter(|b| b != base) {
                let _ = fs::remove_dir(d.clone().scoped(&scope).root);
            }
            let _ = fs::remove_dir(&d.root);
        }
    }
    Ok(())
}

fn charge(drives: &mut [Drive], scoped: Vec<Drive>) {
    for (drive, scoped) in drives.iter_mut().zip(scoped) {
        drive.used = scoped.used;
    }
}

/// The objects that cannot stay where they are. The others are charged to their drives.
fn relocations(base: &Path, old: &[Drive], next: &mut [Drive]) -> Result<Vec<Relocation>, String> {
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
    moves.sort_by_key(|m| std::cmp::Reverse(m.size));
    Ok(moves)
}

fn stage_scope(
    base: &Path,
    old: &[Drive],
    next: &mut [Drive],
    pending: &mut Pending,
    obsolete: &mut Vec<PathBuf>,
    moving: &mut Moving,
) -> Result<(), String> {
    let moves = relocations(base, old, next)?;
    for m in &moves {
        moving.check().map_err(err)?;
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
        moving.add(m.size).map_err(err)?;
    }
    for m in moves {
        for id in m.datasets {
            obsolete.push(old[m.from].root.join(id).join(&m.key));
        }
    }
    Ok(())
}
