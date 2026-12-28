//! Build portable v1 metainfo and verify existing files before enrolling them for seeding.
use super::{ledger, pieces, MAX_INFO_SIZE};
use crate::{
    bencode::{self, Value},
    entry::Source,
    files::FileStore,
    folder,
    protocol::err,
    Hit, Nova, Torrent, BITTORRENT,
};
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

fn portable(path: &str) -> bool {
    folder::valid_path(path)
        && !path.contains('\\')
        && pieces::windows_path(path)
        && path.split('/').all(|s| !s.ends_with(['.', ' ']))
}

fn text(s: &str) -> Value {
    Value::Bytes(s.as_bytes().to_vec())
}

impl Torrent {
    pub fn infohash(&self) -> String {
        hex::encode(&self.infohash)
    }

    /// Does not need an index or an enabled network bridge. Never replaces an existing file.
    pub fn create(data: &Path, output: &Path, trackers: &[String], private: bool) -> Result<Self, String> {
        if private && trackers.is_empty() {
            return Err("A private torrent needs a tracker.".into());
        }
        for tracker in trackers {
            if !url::Url::parse(tracker).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https" | "udp")
                    && url.has_host()
                    && url.port_or_known_default().is_some_and(|p| p != 0)
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
            }) {
                return Err("Use HTTP, HTTPS or UDP tracker URLs without login details.".into());
            }
        }
        if output.exists() {
            return Err(format!("{} already exists. Choose a new file.", output.display()));
        }
        let meta = fs::symlink_metadata(data).map_err(err)?;
        if !(meta.is_file() || meta.is_dir()) {
            return Err("Choose a regular file or directory.".into());
        }
        let data = data.canonicalize().map_err(err)?;
        let name = data.file_name().and_then(|s| s.to_str()).filter(|s| portable(s)).ok_or("Invalid torrent name")?;
        let mut files = Vec::new();
        if meta.is_dir() {
            let mut skipped = 0;
            folder::scan(&data, "", &mut files, &mut skipped)?;
            if skipped != 0 {
                return Err("This folder contains links or special files. Choose a folder of regular files.".into());
            }
            files.sort_by(|a, b| a.0.cmp(&b.0));
        } else {
            files.push((name.to_owned(), data.clone()));
        }
        let mut total = 0u64;
        let mut lengths = vec![];
        for (relative, path) in &files {
            if !portable(relative) || (meta.is_dir() && relative.split('/').next() == Some(".pad")) {
                return Err(format!("Unsupported torrent path {relative}"));
            }
            let len = fs::metadata(path).map_err(err)?.len();
            total = total.checked_add(len).ok_or("Folder is too large")?;
            lengths.push(len);
        }
        if total == 0 {
            return Err("Choose a file or folder with data to share.".into());
        }
        let mut unit = 256 * 1024;
        while total.div_ceil(unit) > 4096 && unit < 16 * 1024 * 1024 {
            unit *= 2;
        }
        if total.div_ceil(unit) > MAX_INFO_SIZE / 20 {
            return Err("Too many pieces for one torrent.".into());
        }
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), text(name));
        info.insert(b"piece length".to_vec(), Value::Int(unit as i64));
        if private {
            info.insert(b"private".to_vec(), Value::Int(1));
        }
        let mut listing = vec![];
        let mut pieces = vec![];
        let mut piece = vec![0; unit as usize];
        let mut filled = 0;
        for ((relative, path), len) in files.iter().zip(lengths) {
            let length = Value::Int(i64::try_from(len).map_err(err)?);
            if meta.is_dir() {
                let path = Value::List(relative.split('/').map(text).collect());
                listing.push(Value::Dict(BTreeMap::from([(b"length".to_vec(), length), (b"path".to_vec(), path)])));
            } else {
                info.insert(b"length".to_vec(), length);
            }
            let mut input = fs::File::open(path).map_err(err)?;
            let mut read = 0;
            loop {
                let n = input.read(&mut piece[filled..]).map_err(err)?;
                if n == 0 {
                    break;
                }
                read += n as u64;
                filled += n;
                if filled == piece.len() {
                    pieces.extend(Sha1::digest(&piece));
                    filled = 0;
                }
            }
            if read != len {
                return Err(format!("{relative} changed while hashing."));
            }
        }
        if filled > 0 {
            pieces.extend(Sha1::digest(&piece[..filled]));
        }
        if meta.is_dir() {
            info.insert(b"files".to_vec(), Value::List(listing));
        }
        info.insert(b"pieces".to_vec(), Value::Bytes(pieces));
        let bytes = bencode::torrent_file(&bencode::encode(&Value::Dict(info)), trackers)?;
        if bytes.len() as u64 > MAX_INFO_SIZE {
            return Err("Torrent metadata exceeds 64 MiB".into());
        }
        let torrent = Self::read(bytes)?;
        let mut temp = tempfile::NamedTempFile::new_in(output.parent().unwrap_or(Path::new("."))).map_err(err)?;
        temp.write_all(&torrent.bytes).map_err(err)?;
        temp.persist_noclobber(output).map_err(err)?;
        Ok(torrent)
    }
}

/// Never use an untrusted name as an absolute path, or follow a link out of the selected tree.
fn member(data: &Path, relative: &str, folder: bool) -> Result<PathBuf, String> {
    let mut path = data.to_owned();
    if folder {
        if !portable(relative) {
            return Err(format!("Invalid torrent path {relative}"));
        }
        for part in relative.split('/') {
            path.push(part);
            if fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?.is_symlink() {
                return Err(format!("Cannot seed through a link at {}", path.display()));
            }
        }
        if !path.canonicalize().map_err(err)?.starts_with(data) {
            return Err("Torrent path leaves the selected folder.".into());
        }
    }
    if !fs::symlink_metadata(&path).map_err(err)?.is_file() {
        return Err(format!("{} is not a regular file.", path.display()));
    }
    Ok(path)
}

impl Nova {
    /// Select the file itself or the root of the torrent's folder. Only verified paths enter the public store.
    pub fn seed_existing(&self, hit: &Hit, data: &Path) -> Result<(), String> {
        if !crate::extensions::is_enabled(&self.profile, BITTORRENT) {
            return Err("Enable the BitTorrent bridge in Settings > Bridges.".into());
        }
        let source = Source::from_json(hit.file.source.as_ref().ok_or("Select a torrent.")?)?;
        let t = source.torrent().ok_or("Select a torrent.")?;
        let (layout, info) = super::fetch_layout(&mut self.fetcher(), &self.public, t)?;
        let torrent = if t.infohash.len() == 32 { bencode::parse_torrent(&info)? } else { bencode::parse_info(&info)? };
        if torrent.folder != hit.file.is_folder() || layout.total == 0 {
            return Err("Select a complete torrent with data to share.".into());
        }
        let meta = fs::symlink_metadata(data).map_err(err)?;
        if (torrent.folder && !meta.is_dir()) || (!torrent.folder && !meta.is_file()) {
            return Err("Choose the matching file or the folder containing the torrent files.".into());
        }
        let data = data.canonicalize().map_err(err)?;
        let staging = tempfile::tempdir_in(&self.profile).map_err(err)?;
        let store = FileStore::open(&staging.path().join("files")).map_err(err)?;
        let mut files = vec![];
        let mut seen = HashSet::new();
        for (i, file) in torrent.files.iter().enumerate().filter(|(_, f)| !f.padding) {
            let path = member(&data, &file.path, torrent.folder)?;
            if !seen.insert(path.clone()) || fs::metadata(&path).map_err(err)?.len() != file.length {
                return Err(format!("{} does not match the torrent.", path.display()));
            }
            let (root, size) = store.verify(&path, None, None).map_err(err)?;
            store.track(&root, &path).map_err(err)?;
            files.push((i as u64, root, size));
        }
        if files.is_empty() || !layout.verify(&store, &files)? {
            return Err("The data failed torrent piece verification. No files were added for seeding.".into());
        }
        let mut taken = HashSet::new();
        for &(_, root, _) in &files {
            if taken.insert(root) {
                let path = store.path(&root);
                let proof = store.object(&root).with_extension("obao");
                if proof.exists() {
                    fs::rename(proof, self.public.object(&root).with_extension("obao")).map_err(err)?;
                }
                self.public.track(&root, &path).map_err(err)?;
            }
        }
        ledger::hold_all(&self.profile, t, &files)?;
        layout.remember(
            &self.profile,
            files.iter().map(|&(i, root, _)| {
                let (start, end, _) = layout.offsets[i as usize];
                (root, start..end)
            }),
        );
        Ok(())
    }
}
