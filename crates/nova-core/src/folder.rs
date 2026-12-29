//! A folder is one index entry. Its file list is a separate verified object.
use crate::{
    access::{Reader, NO_KEY},
    entry::Source,
    files::{hash_bytes, parse_hash, FileStore, Hash, RangeSource},
    index::{Folder, NewFile},
    protocol::{err, hash, MAX_FILE_SIZE},
    torrent, FileEntry, Hit, Nova,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) const MAX_LIST: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_FILES: u64 = 250_000;
pub(crate) const MAX_WORDS: usize = 16 * 1024;
const MAX_PATH: usize = 4096;

/// Field order follows DAG-CBOR canonical key order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderFile {
    /// Position in the equivalent torrent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file: Option<u64>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) root: Option<ByteBuf>,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plain: Option<ByteBuf>,
}

impl FolderFile {
    pub fn root(&self) -> Option<String> {
        self.root.as_ref().map(hex::encode)
    }

    /// The parent path is empty at the top of the folder.
    pub fn split(&self) -> (&str, &str) {
        self.path.rsplit_once('/').unwrap_or(("", &self.path))
    }

    /// A plain description of a file, without content.
    pub fn new(path: &str, size: u64) -> Self {
        Self { file: None, path: path.into(), root: None, size, plain: None }
    }

    fn validate(&self, torrent: bool, encrypted: bool) -> Result<(), String> {
        if !valid_path(&self.path) || self.size > MAX_FILE_SIZE {
            return Err("Invalid path or size in the folder".into());
        }
        for h in self.root.iter().chain(&self.plain) {
            hash(h)?;
        }
        if self.file.is_some() != torrent
            || self.plain.is_some() != encrypted
            || (self.root.is_none() && (!torrent || encrypted))
        {
            return Err("File in the folder does not match its source or encryption".into());
        }
        Ok(())
    }
}

pub(crate) fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH && !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Whether a path or a directory above it is in the set.
pub fn covers(paths: &HashSet<String>, path: &str) -> bool {
    paths.contains(path) || path.match_indices('/').any(|(i, _)| paths.contains(&path[..i]))
}

/// Keep the files at or below any of these paths.
pub(crate) fn choose(files: &mut Vec<FolderFile>, only: &[String], name: &str) -> Result<(), String> {
    let wanted: HashSet<String> = only.iter().map(|path| path.trim_end_matches('/').to_owned()).collect();
    let mut known = HashSet::new();
    for f in files.iter() {
        for end in f.path.match_indices('/').map(|(i, _)| i).chain([f.path.len()]) {
            if let Some(path) = wanted.get(&f.path[..end]) {
                known.insert(path);
            }
        }
    }
    if let Some(path) = wanted.iter().find(|path| !known.contains(path)) {
        return Err(format!("{path:?} is not in {name}"));
    }
    files.retain(|f| covers(&wanted, &f.path));
    Ok(())
}

impl FileEntry {
    pub fn is_folder(&self) -> bool {
        self.files.is_some()
    }

    /// Present one file of this folder as an ordinary entry.
    pub fn member(&self, file: &FolderFile) -> FileEntry {
        let mut source = self.source.clone();
        if let Some(value) = source.as_ref().filter(|s| s["kind"] == "usenet" || s["kind"] == "mirrors") {
            source = match Source::from_json(value) {
                Ok(Source::Usenet(m) | Source::Mirrors(m)) => m.member(file).map(|s| s.to_json()),
                _ => None,
            };
        } else if let (Some(source), Some(n)) = (&mut source, file.file) {
            source["file"] = n.into();
        }
        FileEntry {
            id: self.id,
            name: file.split().1.into(),
            root: file.root(),
            size: file.size,
            plain: file.plain.as_ref().map(hex::encode),
            added_at: self.added_at,
            source,
            path: Some(file.path.clone()),
            ..Default::default()
        }
    }
}

// Definite CBOR lengths bound the allocation before decoding.
fn array_header(n: u64) -> Vec<u8> {
    match n {
        0..=23 => vec![0x80 | n as u8],
        24..=0xff => vec![0x98, n as u8],
        0x100..=0xffff => [&[0x99], &(n as u16).to_be_bytes()[..]].concat(),
        _ => [&[0x9a], &(n as u32).to_be_bytes()[..]].concat(),
    }
}

fn total(files: &[FolderFile]) -> Option<u64> {
    files.iter().try_fold(0u64, |n, f| n.checked_add(f.size)).filter(|n| *n <= MAX_FILE_SIZE)
}

fn check(files: &[FolderFile], torrent: bool, encrypted: bool) -> Result<(), String> {
    if files.is_empty() || files.len() as u64 > MAX_FILES {
        return Err(format!("A folder holds 1–{MAX_FILES} files"));
    }
    files.iter().try_for_each(|f| f.validate(torrent, encrypted))?;
    if let Some(pair) = files.windows(2).find(|w| w[0].path >= w[1].path) {
        return Err(format!("The folder repeats or misplaces {:?}", pair[1].path));
    }
    Ok(())
}

fn decode(data: &[u8], entry: &FileEntry, folder: &Folder, encrypted: bool) -> Result<Vec<FolderFile>, String> {
    if folder.count > MAX_FILES || !data.starts_with(&array_header(folder.count)) {
        return Err("The folder's file list does not match its entry".into());
    }
    let files: Vec<FolderFile> = serde_ipld_dagcbor::from_slice(data).map_err(err)?;
    if serde_ipld_dagcbor::to_vec(&files).map_err(err)? != data {
        return Err("Noncanonical file list".into());
    }
    let torrent = match entry.source.as_ref().map(Source::from_json) {
        Some(Ok(Source::Usenet(m) | Source::Mirrors(m))) => m.torrent.is_some(),
        _ => entry.source.is_some(),
    };
    check(&files, torrent, encrypted)?;
    if total(&files) != Some(entry.size) {
        return Err("The folder's size does not match its files".into());
    }
    Ok(files)
}

/// Searchable terms from every path, limited so that folders stay cheap to scan.
fn words(files: &[FolderFile]) -> String {
    let mut found = BTreeSet::new();
    let mut used = 0;
    for file in files {
        for word in file.path.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
            if word.is_empty() || word.len() > 128 || found.contains(word) {
                continue;
            }
            if used + word.len() + 1 > MAX_WORDS {
                return found.into_iter().collect::<Vec<_>>().join(" ");
            }
            used += word.len() + 1;
            found.insert(word.to_owned());
        }
    }
    found.into_iter().collect::<Vec<_>>().join(" ")
}

pub(crate) fn save(store: &FileStore, reader: &Reader, files: &[FolderFile]) -> Result<Folder, String> {
    check(files, files.first().is_some_and(|f| f.file.is_some()), reader.encrypted())?;
    let data = serde_ipld_dagcbor::to_vec(files).map_err(err)?;
    if data.len() as u64 > MAX_LIST {
        return Err("The folder's file list exceeds 64 MiB".into());
    }
    let (root, size, plain) = match reader {
        Reader::Plain => {
            let (root, size) = store.import_bytes(&data).map_err(err)?;
            (root, size, None)
        }
        Reader::Key(cipher) => {
            let mut tmp = tempfile::NamedTempFile::new_in(store.base()).map_err(err)?;
            tmp.write_all(&data).map_err(err)?;
            let (root, size, plain) = store.import_sealed(tmp.path(), cipher).map_err(err)?;
            (root, size, Some(hex::encode(plain)))
        }
        Reader::Sealed => return Err(NO_KEY.into()),
    };
    Ok(Folder { count: files.len() as u64, size, root: hex::encode(root), plain, words: words(files) })
}

pub(crate) fn open(
    store: &FileStore,
    source: &mut dyn RangeSource,
    reader: &Reader,
    entry: &FileEntry,
) -> Result<Vec<FolderFile>, String> {
    let folder = entry.files.as_ref().ok_or("This entry is not a folder")?;
    let root = parse_hash(&folder.root).ok_or("Bad file list hash")?;
    let data = store.fetch_to_vec(source, &root, folder.size, MAX_LIST).map_err(|e| format!("File list: {e}"))?;
    if hash_bytes(&data) != root {
        return Err("The stored file list is damaged".into());
    }
    match (&folder.plain, reader) {
        (None, Reader::Plain) => decode(&data, entry, folder, false),
        (Some(plain), Reader::Key(cipher)) => {
            let mut out = Vec::with_capacity(data.len());
            cipher.open_file(&parse_hash(plain).ok_or("Bad file list hash")?, data.as_slice(), &mut out)?;
            decode(&out, entry, folder, true)
        }
        (Some(_), Reader::Sealed) => Err(NO_KEY.into()),
        _ => Err("Folder does not match the index's encryption setting".into()),
    }
}

/// Links could escape the chosen folder or loop, so they are left out.
pub(crate) fn scan(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
    skipped: &mut usize,
) -> Result<(), String> {
    for item in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let item = item.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = item.path();
        let name = item.file_name().into_string().map_err(|_| format!("{} is not valid Unicode", path.display()))?;
        let kind = item.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        // Managed storage may be underneath a folder selected for publication.
        if (kind.is_dir()
            && (name == ".nova-published"
                || name.starts_with(".nova-boundary-")
                || name
                    .strip_prefix("nova-preservation-")
                    .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))))
            || (kind.is_file() && name.ends_with(".nova-part"))
        {
            *skipped += 1;
            continue;
        }
        let name = format!("{prefix}{name}");
        if kind.is_dir() {
            scan(&path, &format!("{name}/"), out, skipped)?;
        } else if kind.is_file() {
            if !valid_path(&name) || out.len() as u64 == MAX_FILES {
                return Err(format!("{name}: the path is too long or the folder has over {MAX_FILES} files"));
            }
            out.push((name, path));
        } else {
            *skipped += 1;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Added {
    pub added: usize,
    /// Folders joined with an equivalent torrent already in the index.
    pub linked: usize,
    /// Links and special files left out of folders.
    pub skipped: usize,
}

impl Nova {
    /// Read a folder's verified file list, fetching it on first use.
    pub fn folder_files(&self, hit: &Hit) -> Result<Vec<FolderFile>, String> {
        let node = self.of(&hit.index_id);
        let mut source = node.fetcher();
        if let Some(version) = hit.version.as_deref().and_then(parse_hash) {
            source = source.routed(version);
        }
        let encrypted = hit.file.files.as_ref().is_some_and(|f| f.plain.is_some());
        let reader = if encrypted { node.record_reader(hit)? } else { Reader::Plain };
        open(&node.files, &mut source, &reader, &hit.file)
    }

    /// Add an entry of a public index to one of your own, or just a file or subfolder of it, without downloading it.
    /// Returns whether this device holds the contents, so readers of your index can get them from you.
    pub fn add_entry(&self, id: &str, hit: &Hit, path: Option<&str>) -> Result<bool, String> {
        let access = self.index_access(&hit.index_id)?;
        if access.peered || access.encrypted {
            return Err("Entries of private and encrypted indexes cannot be added to other indexes.".into());
        }
        let node = self.of(id);
        let index = crate::local_index(&node.dir, id)?;
        let source = if let Some(version) = &hit.version {
            crate::protocol::catalog(&self.of(&hit.index_id).files, version)?.1
        } else {
            self.index_config(&hit.index_id)?
        };
        if let Some(listed) = hit.file.index() {
            node.list_index(id, &index, &listed, &hit.file.fields, &source)?;
            return Ok(true);
        }
        let access = self.index_access(id)?;
        if access.peered || access.encrypted {
            return Err(
                "Private and encrypted indexes hold their own copies. Download the file and add it from disk.".into()
            );
        }
        let mut entry = hit.file.clone();
        let mut files = if entry.is_folder() { self.folder_files(hit)? } else { vec![] };
        if let Some(path) = path {
            if let Some(file) = files.iter().find(|f| f.path == path) {
                entry = entry.member(file);
                files.clear();
            } else {
                if entry.source.is_some() {
                    return Err("Add the whole torrent or single files of it.".into());
                }
                let below = format!("{path}/");
                files.retain_mut(|f| {
                    let rest = f.path.strip_prefix(&below).map(String::from);
                    rest.map(|rest| f.path = rest).is_some()
                });
                if files.is_empty() {
                    return Err(format!("{} has no {path}", entry.name));
                }
                entry.name = path.rsplit('/').next().unwrap_or(path).into();
                entry.size = total(&files).ok_or("The folder is too large")?;
                entry.fields = Map::new();
            }
            entry.path = None;
        }
        if !files.is_empty() {
            entry.files = Some(save(&self.files, &Reader::Plain, &files)?);
        }
        if crate::index::contains(&index, &entry)? {
            return Err(format!("“{}” is already in this index.", entry.name));
        }
        let mut new = crate::entry::FileManifest::from_entry(&entry)?.to_new_file().map_err(err)?;
        if let Some(bridge) = &mut new.source {
            // Publishing describes the torrent's pieces, so its dictionary has to be here.
            let mut source = self.fetcher();
            if let Some(version) = hit.version.as_deref().and_then(parse_hash) {
                source = source.routed(version);
            }
            self.prepare_bridge(&mut source, bridge)?;
        }
        let mut roots = new.root.iter().copied().chain(files.iter().filter_map(|f| parse_hash(&f.root()?)));
        let held = roots.all(|root| self.files.has(&root));
        if source.semantics.properties.is_empty() && self.index_config(id)?.semantics.properties.is_empty() {
            self.insert(&index, &Reader::Plain, vec![(new, files)], &Map::new(), Added::default())?;
        } else {
            let _lock = crate::write_lock(&node.dir)?;
            crate::index::add_from(&index, &[new], Some(&source))?;
        }
        Ok(held)
    }

    pub(crate) fn prepare_bridge(&self, source: &mut crate::net::Fetcher, bridge: &mut Source) -> Result<(), String> {
        if let Some(t) = bridge.torrent_mut() {
            let (layout, _) = torrent::fetch_layout(source, &self.files, t)?;
            let trackers = std::mem::take(&mut t.trackers);
            t.trackers = torrent::ledger::separate(&self.profile, &t.infohash, trackers, layout.private)?;
        }
        if let Source::Usenet(m) | Source::Mirrors(m) = bridge {
            for map in &m.maps {
                map.load(self, source)?;
            }
        }
        Ok(())
    }

    pub(crate) fn read_folder(
        &self,
        reader: &Reader,
        dir: &Path,
        fields: &Map<String, Value>,
    ) -> Result<(NewFile, Vec<FolderFile>, usize), String> {
        let shown = |e: std::io::Error| format!("{}: {e}", dir.display());
        let dir = dir.canonicalize().map_err(shown)?;
        let name = dir.file_name().and_then(|n| n.to_str()).ok_or("The folder needs a Unicode name")?.to_owned();
        let (mut paths, mut skipped) = (vec![], 0);
        scan(&dir, "", &mut paths, &mut skipped)?;
        if paths.is_empty() {
            return Err(format!("{name} has no files"));
        }
        paths.sort();
        let mut files = Vec::with_capacity(paths.len());
        for (path, source) in paths {
            let (root, size, plain) = self.import(reader, &source).map_err(|e| format!("{path}: {e}"))?;
            files.push(FolderFile {
                file: None,
                path,
                root: Some(root.to_vec().into()),
                size,
                plain: plain.map(|h| h.to_vec().into()),
            });
        }
        let size = total(&files).ok_or("The folder is too large")?;
        let entry = NewFile { root: None, ..NewFile::native(&name, [0; 32], size, fields.clone()) };
        Ok((entry, files, skipped))
    }

    pub(crate) fn import(&self, reader: &Reader, path: &Path) -> Result<(Hash, u64, Option<Hash>), String> {
        match reader {
            Reader::Plain => self.files.import_path(path).map(|(root, size)| (root, size, None)).map_err(err),
            Reader::Key(cipher) => {
                self.files.import_sealed(path, cipher).map(|(root, size, plain)| (root, size, Some(plain))).map_err(err)
            }
            Reader::Sealed => Err(NO_KEY.into()),
        }
    }

    /// Join a stored folder and a torrent once every piece matches.
    pub(crate) fn link(
        &self,
        index: &Path,
        new: &NewFile,
        files: &[FolderFile],
        fields: &Map<String, Value>,
    ) -> Result<bool, String> {
        for old in crate::index::folders(index, new.size)? {
            if old.files.as_ref().is_none_or(|f| f.plain.is_some() || f.count != files.len() as u64) {
                continue;
            }
            let Ok(previous) = old.source.as_ref().map(Source::from_json).transpose() else { continue };
            let before = previous.as_ref().and_then(Source::torrent);
            let incoming = new.source.as_ref().and_then(Source::torrent);
            let (t, bridge, local) = match (before, incoming) {
                (None, Some(t)) => (t, new.source.as_ref(), previous.as_ref()),
                (Some(t), None) => (t, previous.as_ref(), new.source.as_ref()),
                _ => continue,
            };
            let Ok(known) = open(&self.files, &mut self.files.clone(), &Reader::Plain, &old) else { continue };
            let (native, bridged) = if incoming.is_some() { (&known[..], files) } else { (files, &known[..]) };
            if native.iter().zip(bridged).any(|(a, b)| {
                (&a.path, a.size) != (&b.path, b.size) || a.root.is_none() || (b.root.is_some() && b.root != a.root)
            }) {
                continue;
            }
            let Some(mut source) = bridge.cloned() else { continue };
            if let Some(Source::Usenet(m) | Source::Mirrors(m)) = local {
                let mut merged = m.clone();
                merged.torrent = Some(t.clone());
                if let Source::Usenet(other) | Source::Mirrors(other) = source {
                    for link in other.links {
                        if !merged.links.contains(&link) {
                            merged.links.push(link);
                        }
                    }
                    for map in other.maps {
                        if !merged.maps.contains(&map) {
                            merged.maps.push(map);
                        }
                    }
                }
                source = merged.into_source();
            }
            let joined: Vec<_> =
                native.iter().zip(bridged).map(|(a, b)| FolderFile { file: b.file, ..a.clone() }).collect();
            let (layout, _) = torrent::fetch_layout(&mut self.files.clone(), &self.files, t)?;
            let parts = joined
                .iter()
                .map(|f| Ok((f.file.ok_or("Missing torrent position")?, hash(f.root.as_ref().unwrap())?, f.size)))
                .collect::<Result<Vec<_>, String>>()?;
            if !layout.verify(&self.files, &parts)? {
                continue;
            }
            let mut next = FileEntry {
                files: Some(save(&self.files, &Reader::Plain, &joined)?),
                source: Some(source.to_json()),
                ..old.clone()
            };
            for (key, value) in &new.fields {
                if fields.contains_key(key) || !next.fields.contains_key(key) {
                    next.fields.insert(key.clone(), value.clone());
                }
            }
            crate::index::replace(index, &old, &next)?;
            // Serve the torrent's pieces from the stored files.
            let spans = parts.iter().map(|&(file, root, size)| Ok((root, layout.interval(file, size)?)));
            layout.remember(&self.dir, spans.collect::<Result<Vec<_>, String>>()?);
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
