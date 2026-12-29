//! Publish a Usenet mirror only after independently authenticating the entire file.
mod wire;
use crate::{
    entry::{Source, TorrentSource},
    files::{hash_bytes, parse_hash, Hash},
    mirrors::{Mirrors, Pieces},
    protocol::{err, hash},
    transfers::check_cancel,
    DownloadCancel, FileEntry, Nova, USENET,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use wire::{Bodies, Server};

pub(crate) const MAX_MAP: u64 = 64 << 20;

// Field order is canonical DAG-CBOR. Article IDs live in separate native
// objects so that even large postings fit in a signed file manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Map {
    pub file: ByteBuf,
    pub root: ByteBuf,
    pub size: u64,
}

struct Article<'a> {
    id: &'a str,
    size: u32,
    digest: Hash,
}

impl Article<'_> {
    fn append(&self, map: &mut Vec<u8>) -> Result<(), String> {
        if !wire::valid_id(self.id) || map.len() + 37 + self.id.len() > MAX_MAP as usize {
            return Err("Invalid or oversized article map".into());
        }
        map.extend(self.size.to_be_bytes());
        map.extend(self.digest);
        map.push(self.id.len() as u8);
        map.extend(self.id.as_bytes());
        Ok(())
    }

    fn next<'a>(map: &mut &'a [u8]) -> Result<Article<'a>, String> {
        let (head, rest) = map.split_at_checked(37).ok_or("Truncated article map")?;
        let (id, rest) = rest.split_at_checked(head[36] as usize).ok_or("Truncated message ID")?;
        *map = rest;
        let id = std::str::from_utf8(id).map_err(err)?;
        let size = u32::from_be_bytes(head[..4].try_into().unwrap());
        if !wire::valid_id(id) || !(1..=wire::MAX_ARTICLE).contains(&(size as usize)) {
            return Err("Invalid article map".into());
        }
        Ok(Article { id, size, digest: hash(&head[4..36])? })
    }
}

fn enabled(node: &Nova) -> Result<(), String> {
    if !crate::extensions::is_enabled(node.directory(), USENET) {
        return Err("Enable the Usenet bridge first".into());
    }
    Ok(())
}

impl Nova {
    fn nzb_index(&self, index: &str) -> Result<PathBuf, String> {
        enabled(self)?;
        let access = self.index_access(index)?;
        if access.peered || access.encrypted {
            return Err("Private indexes cannot use Usenet".into());
        }
        crate::local_index(&self.dir, index)
    }

    /// Ingest one posting using an independently obtained BLAKE3 root.
    pub fn import_nzb(
        &self,
        index: &str,
        path: &Path,
        number: usize,
        name: &str,
        size: u64,
        blake3: &str,
    ) -> Result<crate::Added, String> {
        let db = self.nzb_index(index)?;
        let root = parse_hash(blake3).ok_or("Expected a BLAKE3 file hash")?;
        let mut entry = crate::NewFile::native(name, root, size, Default::default());
        if name.is_empty()
            || name.contains(['/', '\\', '\0'])
            || name.len() > 4096
            || size == 0
            || size > crate::protocol::MAX_FILE_SIZE
        {
            return Err("Invalid filename or size".into());
        }
        let ids = wire::select(path, number)?;
        let mut server = Server::connect(self.directory())?;
        let map = self.ingest(&ids, size, Some(root), None, &mut server)?;
        entry.source = Some(Source::Usenet(Mirrors { maps: vec![map], ..Default::default() }));
        self.insert(&db, &crate::access::Reader::Plain, vec![(entry, vec![])], &Default::default(), Default::default())
    }

    /// Attach another posting without losing the original torrent or native identity.
    pub fn attach_nzb(
        &self,
        index: &str,
        id: u64,
        member: Option<&str>,
        path: &Path,
        number: usize,
    ) -> Result<(), String> {
        let db = self.nzb_index(index)?;
        let ids = wire::select(path, number)?;
        self.attach_articles(index, &db, id, member, &ids, || Server::connect(self.directory()))
    }

    fn attach_articles<B: Bodies>(
        &self,
        index: &str,
        db: &Path,
        id: u64,
        member: Option<&str>,
        ids: &[String],
        connect: impl FnOnce() -> Result<B, String>,
    ) -> Result<(), String> {
        self.attach_mirror(index, db, id, member, |size, expected, pieces, mirrors| {
            let map = self.ingest(ids, size, expected, pieces, &mut connect()?)?;
            let root = hash(&map.file)?;
            if !mirrors.maps.contains(&map) {
                mirrors.maps.push(map);
            }
            Ok(root)
        })
    }

    fn ingest(
        &self,
        ids: &[String],
        size: u64,
        expected: Option<Hash>,
        torrent: Option<&Pieces<'_>>,
        server: &mut impl Bodies,
    ) -> Result<Map, String> {
        if size == 0 || (expected.is_none() && torrent.is_none()) {
            return Err("Missing verification data".into());
        }
        let cancel = DownloadCancel::new();
        let mut tmp = tempfile::NamedTempFile::new_in(self.files.publication_dir().map_err(err)?).map_err(err)?;
        let mut out = Vec::new();
        let mut offset = 0;
        let mut sum = blake3::Hasher::new();
        for id in ids {
            enabled(self)?;
            let data = wire::decode(&server.body(id, &cancel)?, offset, size)?;
            Article { id, size: data.len() as u32, digest: hash_bytes(&data) }.append(&mut out)?;
            tmp.write_all(&data).map_err(err)?;
            offset += data.len() as u64;
            sum.update(&data);
        }
        let root = *sum.finalize().as_bytes();
        self.adopt_mirror(tmp, root, size, expected, torrent, &cancel)?;
        let (map, len) = self.files.import_bytes(&out).map_err(err)?;
        Ok(Map { file: root.to_vec().into(), root: map.to_vec().into(), size: len })
    }
}

impl Map {
    pub fn load(&self, node: &Nova, source: &mut crate::net::Fetcher) -> Result<Vec<u8>, String> {
        let root = hash(&self.root)?;
        let data = node.files.fetch_to_vec(source, &root, self.size, MAX_MAP).map_err(err)?;
        if data.len() as u64 != self.size || hash_bytes(&data) != root {
            return Err("Damaged Usenet map".into());
        }
        Ok(data)
    }
}

impl Nova {
    pub(crate) fn retrieve_usenet(
        &self,
        file: &FileEntry,
        mirrors: &Mirrors,
        version: Option<Hash>,
        party: &crate::transfers::Party,
        cancel: &DownloadCancel,
        mut report: impl FnMut(u64),
    ) -> Result<PathBuf, String> {
        enabled(self)?;
        let root = file.root.as_deref().and_then(parse_hash).ok_or("Missing native root")?;
        if self.dir != self.profile
            || file.plain.is_some()
            || self.files.has(&root)
            || file.size > crate::protocol::MAX_FILE_SIZE
        {
            return Err("Cannot use Usenet for this file".into());
        }
        let mut source = self.fetcher().cancellable(cancel);
        if let Some(v) = version {
            source = source.routed(v);
        }
        let mut error = "No matching Usenet map".to_string();
        for map in &mirrors.maps {
            check_cancel(cancel)?;
            if map.file.as_slice() != root {
                continue;
            }
            let result = map.load(self, &mut source).and_then(|data| {
                self.restore_articles(
                    &root,
                    file.size,
                    &data,
                    mirrors.torrent.as_ref(),
                    party.native_partial(self, &root, -2)?,
                    cancel,
                    &mut report,
                    || {
                        let mut server = Server::connect(self.directory())?;
                        server.root = Some(root);
                        Ok(server)
                    },
                )
            });
            match result {
                Ok(path) if self.native_file(&root, -2).as_ref() == Some(&path) => return Ok(path),
                Ok(_) => return Err("The Usenet partial was replaced. Nova left it untouched.".into()),
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_articles<B: Bodies>(
        &self,
        root: &Hash,
        size: u64,
        mut map: &[u8],
        torrent: Option<&TorrentSource>,
        path: PathBuf,
        cancel: &DownloadCancel,
        report: &mut impl FnMut(u64),
        mut connect: impl FnMut() -> Result<B, String>,
    ) -> Result<PathBuf, String> {
        // Check the complete plan before spending provider bandwidth.
        let mut scan = map;
        let mut total = 0;
        while !scan.is_empty() {
            total += Article::next(&mut scan)?.size as u64;
        }
        if total != size || size == 0 {
            return Err("Article map does not cover file".into());
        }
        let mut output =
            std::fs::File::options().read(true).write(true).create(true).truncate(false).open(&path).map_err(err)?;
        output.try_lock().map_err(|_| "Another Usenet download is running")?;
        let mut partials = vec![output.try_clone().map_err(err)?];
        if let Some(f) = self.native_file(root, -1).and_then(|p| std::fs::File::open(p).ok()) {
            partials.push(f);
        }
        if let Some(t) = torrent {
            let key = format!("{}-{}.pieces", hex::encode(&t.info_root), t.file()?);
            if let Ok(f) = std::fs::File::open(self.partial_file(t).unwrap_or_else(|| self.dir.join("files").join(key)))
            {
                partials.push(f);
            }
        }
        let mut server = None;
        let mut offset = 0;
        while !map.is_empty() {
            check_cancel(cancel)?;
            enabled(self)?;
            let part = Article::next(&mut map)?;
            let mut data = vec![0; part.size as usize];
            let reused = partials.iter_mut().any(|f| {
                f.seek(SeekFrom::Start(offset)).and_then(|_| f.read_exact(&mut data)).is_ok()
                    && hash_bytes(&data) == part.digest
            });
            if !reused {
                let connection = match &mut server {
                    Some(connection) => connection,
                    None => server.insert(connect()?),
                };
                data = wire::decode(&connection.body(part.id, cancel)?, offset, size)?;
                if data.len() != part.size as usize || hash_bytes(&data) != part.digest {
                    return Err("Usenet article failed BLAKE3 verification".into());
                }
            }
            output.seek(SeekFrom::Start(offset)).map_err(err)?;
            output.write_all(&data).map_err(err)?;
            offset += part.size as u64;
            report(offset);
        }
        output.set_len(size).map_err(err)?;
        output.sync_all().map_err(err)?;
        drop(partials);
        drop(output);
        check_cancel(cancel)?;
        self.files.verify(&path, Some(root), Some(cancel)).map_err(err)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests;
