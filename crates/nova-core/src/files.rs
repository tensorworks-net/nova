use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use bao_tree::io::outboard::PreOrderOutboard;
use bao_tree::io::sync::{decode_ranges, encode_ranges_validated, CreateOutboard};
use bao_tree::{BaoTree, BlockSize, ChunkNum, ChunkRanges};

pub type Hash = [u8; 32];

struct DownloadReader<'a>(fs::File, &'a crate::DownloadCancel);

impl Read for DownloadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.is_cancelled() {
            return Err(io::Error::other(crate::DOWNLOAD_CANCELLED));
        }
        self.0.read(buf)
    }
}

pub(crate) fn download_reader<'a>(path: &Path, cancel: &'a crate::DownloadCancel) -> io::Result<impl Read + 'a> {
    Ok(DownloadReader(fs::File::open(path)?, cancel))
}

pub fn hash_bytes(bytes: &[u8]) -> Hash {
    *blake3::hash(bytes).as_bytes()
}

pub fn parse_hash(hex_str: &str) -> Option<Hash> {
    let bytes = hex::decode(hex_str.trim()).ok()?;
    bytes.try_into().ok()
}

#[derive(Debug)]
pub enum FetchError {
    Io(io::Error),
    NotFound(Hash),
    Corrupt(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::Io(e) => write!(f, "{e}"),
            FetchError::NotFound(h) => write!(f, "{} not found on any peer", hex::encode(h)),
            FetchError::Corrupt(msg) => write!(f, "corrupt data: {msg}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<io::Error> for FetchError {
    fn from(e: io::Error) -> Self {
        FetchError::Io(e)
    }
}

/// Bao proofs group sixteen 1 KiB chunks.
pub const BLOCK_SIZE: BlockSize = BlockSize::from_chunk_log(4);
/// Range boundaries must coincide with chunk groups.
pub const RANGE_BYTES: u64 = 1024 * 1024;
pub const MAX_ENCODED: usize = RANGE_BYTES as usize + 64 * 1024;
pub const MAX_WHOLE: u64 = RANGE_BYTES;

const CHUNK: u64 = 1024;

pub trait RangeSource {
    /// Small objects that will be read next, in this order. A source may then get many of them at once.
    fn expect(&mut self, _next: Vec<Hash>) {}
    fn fetch_range(&mut self, root: &Hash, start: u64, size: u64) -> Result<Vec<u8>, FetchError>;
    fn fetch_whole(&mut self, root: &Hash) -> Result<(u64, Vec<u8>), FetchError>;
}

fn tree_for(size: u64) -> BaoTree {
    BaoTree::new(size, BLOCK_SIZE)
}

fn ranges_for(start: u64, len: u64) -> ChunkRanges {
    ChunkRanges::from(ChunkNum(start / CHUNK)..ChunkNum((start + len).div_ceil(CHUNK)))
}

fn corrupt(what: impl fmt::Display) -> FetchError {
    FetchError::Corrupt(what.to_string())
}

fn needs_outboard(size: u64) -> bool {
    tree_for(size).outboard_size() > 0
}

#[derive(Clone)]
pub struct FileStore {
    pub(crate) heads: std::sync::Arc<crate::sync::Cache>,
    pub(crate) routes: std::sync::Arc<crate::distributed::Routes>,
    /// Only sessions authenticated with this key may read the store.
    pub(crate) peering: Option<crate::access::Secret>,
    pub(crate) realms: Option<std::sync::Arc<crate::access::Realms>>,
    dir: PathBuf,
}

impl FileStore {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut store = Self {
            dir: dir.to_path_buf(),
            heads: Default::default(),
            routes: Default::default(),
            peering: None,
            realms: None,
        };
        store.realms = Some(std::sync::Arc::new(crate::access::Realms::new(store.base().to_owned())));
        Ok(store)
    }

    pub(crate) fn private(dir: &Path, key: crate::access::Secret) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            heads: std::sync::Arc::new(crate::sync::Cache::private(key.clone())),
            routes: Default::default(),
            peering: Some(key),
            realms: None,
        })
    }

    pub(crate) fn base(&self) -> &Path {
        self.dir.parent().unwrap_or(&self.dir)
    }
    pub fn path(&self, hash: &Hash) -> PathBuf {
        self.dir.join(hex::encode(hash))
    }

    fn outboard_path(&self, hash: &Hash) -> PathBuf {
        self.dir.join(format!("{}.obao", hex::encode(hash)))
    }

    pub fn has(&self, hash: &Hash) -> bool {
        self.size(hash).ok().flatten().is_some()
    }

    pub fn size(&self, hash: &Hash) -> io::Result<Option<u64>> {
        let size = match fs::metadata(self.path(hash)) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if needs_outboard(size) && !self.outboard_path(hash).is_file() {
            return Ok(None);
        }
        Ok(Some(size))
    }

    pub fn get(&self, hash: &Hash) -> io::Result<Option<Vec<u8>>> {
        if !self.has(hash) {
            return Ok(None);
        }
        Ok(Some(fs::read(self.path(hash))?))
    }

    pub fn import_path(&self, source: &Path) -> io::Result<(Hash, u64)> {
        let tmp = self.dir.join(format!("import-{}-{}", std::process::id(), rand::random::<u64>()));
        fs::copy(source, &tmp)?;
        let result = self.adopt(&tmp, None, None);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub(crate) fn import_sealed(&self, source: &Path, cipher: &crate::access::Cipher) -> io::Result<(Hash, u64, Hash)> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        let plain = cipher.seal_file(source, &mut tmp)?;
        let (root, size) = self.adopt(&tmp.into_temp_path(), None, None)?;
        Ok((root, size, plain))
    }

    pub fn import_bytes(&self, bytes: &[u8]) -> io::Result<(Hash, u64)> {
        let tmp = self.dir.join(format!("import-{}-{}", std::process::id(), rand::random::<u64>()));
        fs::write(&tmp, bytes)?;
        let result = self.adopt(&tmp, None, None);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn adopt(
        &self,
        tmp: &Path,
        expected: Option<&Hash>,
        cancel: Option<&crate::DownloadCancel>,
    ) -> io::Result<(Hash, u64)> {
        let size = fs::metadata(tmp)?.len();
        let tree = tree_for(size);
        let mut proof = tempfile::NamedTempFile::new_in(&self.dir)?;
        let mut outboard = PreOrderOutboard { root: blake3::hash(&[]), tree, data: proof.as_file_mut() };
        if let Some(cancel) = cancel {
            outboard.init_from(download_reader(tmp, cancel)?)?;
        } else {
            outboard.init_from(fs::File::open(tmp)?)?;
        }
        let root: Hash = outboard.root.into();
        if expected.is_some_and(|h| *h != root) {
            fs::remove_file(tmp)?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Resumed file failed final verification. Retry to start over.",
            ));
        }
        if self.has(&root) {
            fs::remove_file(tmp)?;
        } else {
            fs::rename(tmp, self.path(&root))?;
            if needs_outboard(size) {
                proof.persist(self.outboard_path(&root))?;
            }
            self.share(&root, size);
        }
        Ok((root, size))
    }

    /// Hard links share storage without sharing lookup scope.
    fn share(&self, root: &Hash, size: u64) {
        if size < RANGE_BYTES {
            return;
        }
        let name = hex::encode(root);
        for base in crate::access::bases(self.base()) {
            let other = base.join("files").join(&name);
            if base == self.base() || !fs::metadata(&other).is_ok_and(|m| m.is_file() && m.len() == size) {
                continue;
            }
            let intact = fs::File::open(&other)
                .and_then(|f| Ok(blake3::Hasher::new().update_reader(f)?.finalize() == *root))
                .unwrap_or(false);
            let link = self.dir.join(format!("{name}.link-{}", rand::random::<u64>()));
            if intact && fs::hard_link(&other, &link).is_ok() {
                if fs::rename(&link, self.path(root)).is_err() {
                    let _ = fs::remove_file(&link);
                }
                return;
            }
        }
    }

    pub(crate) fn import_download(
        &self,
        source: &Path,
        expected: Option<&Hash>,
        size: u64,
        cancel: &crate::DownloadCancel,
    ) -> io::Result<(Hash, u64)> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        if io::copy(&mut download_reader(source, cancel)?, &mut tmp)? != size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Torrent size differs from the signed file"));
        }
        self.adopt(&tmp.into_temp_path(), expected, Some(cancel))
    }

    /// Take over a finished file, without a second copy where its folder is on the same drive.
    pub(crate) fn take(
        &self,
        source: &Path,
        expected: Option<&Hash>,
        size: u64,
        cancel: &crate::DownloadCancel,
    ) -> io::Result<Hash> {
        if fs::metadata(source)?.len() != size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Torrent size differs from the signed file"));
        }
        match self.adopt(source, expected, Some(cancel)) {
            Ok((root, _)) => Ok(root),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                let (root, _) = self.import_download(source, expected, size, cancel)?;
                fs::remove_file(source)?;
                Ok(root)
            }
            Err(e) => Err(e),
        }
    }

    /// Delete a file. Returns whether it was there.
    pub(crate) fn remove(&self, hash: &Hash) -> bool {
        let removed = fs::remove_file(self.path(hash)).is_ok();
        let _ = fs::remove_file(self.outboard_path(hash));
        removed
    }

    pub(crate) fn finish_download(
        &self,
        tmp: &Path,
        expected: &Hash,
        cancel: &crate::DownloadCancel,
    ) -> Result<PathBuf, String> {
        self.adopt(tmp, Some(expected), Some(cancel)).map_err(crate::protocol::err)?;
        Ok(self.path(expected))
    }
    fn finish(&self, tmp: &Path, outboard: &[u8], root: &Hash) -> io::Result<()> {
        let final_path = self.path(root);
        if self.has(root) {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        if outboard.is_empty() {
            fs::rename(tmp, &final_path)?;
            return Ok(());
        }
        let obao_tmp = self.dir.join(format!("{}.obao.tmp-{}", hex::encode(root), rand::random::<u64>()));
        fs::write(&obao_tmp, outboard)?;
        fs::rename(tmp, &final_path)?;
        fs::rename(&obao_tmp, self.outboard_path(root))?;
        Ok(())
    }

    pub fn encode_whole(&self, hash: &Hash) -> io::Result<Option<(u64, Vec<u8>)>> {
        let Some(size) = self.size(hash)? else {
            let Some(data) = self.whole(hash)? else { return Ok(None) };
            return Ok(Some((data.len() as u64, encoded(&data)?)));
        };
        if size > MAX_WHOLE {
            return Ok(None);
        }
        if size == 0 {
            return Ok(Some((0, Vec::new())));
        }
        Ok(self.encode_range(hash, 0, size)?.map(|encoded| (size, encoded)))
    }

    /// The contents of a small object that is stored or preserved here.
    pub(crate) fn whole(&self, hash: &Hash) -> io::Result<Option<Vec<u8>>> {
        let fits = |data: &Vec<u8>| data.len() as u64 <= MAX_WHOLE && hash_bytes(data) == *hash;
        if let Some(size) = self.size(hash)? {
            return Ok(if size > MAX_WHOLE { None } else { self.get(hash)?.filter(fits) });
        }
        let kept = crate::replication::object(self.base(), &hex::encode(hash)).filter(fits);
        Ok(kept.or_else(|| crate::replication::small(self.base(), hash)))
    }

    pub fn encode_range(&self, hash: &Hash, start: u64, len: u64) -> io::Result<Option<Vec<u8>>> {
        Ok(self.payload(hash, start, len, 0)?.map(|(_, encoded)| encoded))
    }

    /// A range for a reader that accepts these codecs. It is compressed only if this device keeps it that way.
    pub(crate) fn payload(
        &self,
        hash: &Hash,
        start: u64,
        len: u64,
        accepted: u8,
    ) -> io::Result<Option<crate::replication::Payload>> {
        let Some(size) = self.size(hash)? else {
            return Ok(crate::replication::range(self.base(), hash, start, len, accepted));
        };
        if !start.is_multiple_of(CHUNK) || len == 0 || len > RANGE_BYTES || start.saturating_add(len) > size {
            return Ok(None);
        }
        let proof = if needs_outboard(size) { self.outboard_path(hash) } else { self.path(hash) };
        let outboard = PreOrderOutboard { root: (*hash).into(), tree: tree_for(size), data: fs::File::open(proof)? };
        let data = fs::File::open(self.path(hash))?;
        let mut encoded = Vec::with_capacity(len as usize + 4096);
        encode_ranges_validated(&data, &outboard, &ranges_for(start, len), &mut encoded).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("stored file {} is damaged: {e}", hex::encode(hash)))
        })?;
        Ok(Some((crate::compression::NONE, encoded)))
    }

    pub fn fetch(
        &self,
        source: &mut dyn RangeSource,
        root: &Hash,
        size: u64,
        progress: &mut dyn FnMut(u64),
    ) -> Result<PathBuf, FetchError> {
        if let Some(stored) = self.size(root)? {
            if stored != size {
                return Err(corrupt("stored size differs from the manifest"));
            }
            progress(size);
            return Ok(self.path(root));
        }
        let tmp = self.dir.join(format!("{}.part-{}", hex::encode(root), rand::random::<u64>()));
        let result = self.fetch_into(source, root, size, &tmp, progress);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.map(|()| self.path(root))
    }

    fn fetch_into(
        &self,
        source: &mut dyn RangeSource,
        root: &Hash,
        size: u64,
        tmp: &Path,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), FetchError> {
        let tree = tree_for(size);
        let mut outboard =
            PreOrderOutboard { root: blake3::Hash::from(*root), tree, data: vec![0u8; tree.outboard_size() as usize] };
        let mut file = fs::File::create(tmp)?;
        progress(0);
        if size == 0 && *root != hash_bytes(&[]) {
            return Err(corrupt("empty string does not match its root"));
        }
        let mut start = 0;
        while start < size {
            let len = RANGE_BYTES.min(size - start);
            let encoded = source.fetch_range(root, start, size)?;
            decode_into(&mut file, &mut outboard, root, start, len, encoded)?;
            start += len;
            progress(start);
        }
        file.sync_all()?;
        drop(file);
        self.finish(tmp, &outboard.data, root)?;
        Ok(())
    }

    pub fn fetch_to_vec(
        &self,
        source: &mut dyn RangeSource,
        root: &Hash,
        size: u64,
        max: u64,
    ) -> Result<Vec<u8>, FetchError> {
        if size > max {
            return Err(corrupt(format!("{size} bytes is more than the {max} allowed here")));
        }
        let path = self.fetch(source, root, size, &mut |_| {})?;
        let mut bytes = Vec::with_capacity(size as usize);
        fs::File::open(path)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn fetch_small(&self, source: &mut dyn RangeSource, root: &Hash) -> Result<Vec<u8>, FetchError> {
        if self.size(root)?.is_some_and(|size| size > MAX_WHOLE) {
            return Err(corrupt("Oversized cached object"));
        }
        if let Some(bytes) = self.get(root)? {
            if hash_bytes(&bytes) != *root {
                return Err(corrupt("Damaged cached object"));
            }
            return Ok(bytes);
        }
        let (size, encoded) = source.fetch_whole(root)?;
        if size > MAX_WHOLE {
            return Err(corrupt(format!("{} is {size} bytes, too big to fetch by hash alone", hex::encode(root))));
        }
        let tree = tree_for(size);
        let mut outboard =
            PreOrderOutboard { root: blake3::Hash::from(*root), tree, data: vec![0u8; tree.outboard_size() as usize] };
        let mut bytes = Vec::with_capacity(size as usize);
        if size == 0 {
            if *root != hash_bytes(&[]) {
                return Err(corrupt("empty string does not match its root"));
            }
        } else {
            decode_into(&mut bytes, &mut outboard, root, 0, size, encoded)?;
        }
        let tmp = self.dir.join(format!("{}.part-{}", hex::encode(root), rand::random::<u64>()));
        fs::write(&tmp, &bytes)?;
        self.finish(&tmp, &outboard.data, root)?;
        Ok(bytes)
    }
}

/// Contents of at most one range with their proof, as peers send them.
pub(crate) fn encoded(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoded = vec![];
    if !data.is_empty() {
        let outboard = bao_tree::io::outboard::PreOrderMemOutboard::create(data, BLOCK_SIZE);
        encode_ranges_validated(data, &outboard, &ranges_for(0, data.len() as u64), &mut encoded)
            .map_err(io::Error::other)?;
    }
    Ok(encoded)
}

/// Verify the range without allocating a full outboard.
pub(crate) fn verified(root: &Hash, size: u64, start: u64, encoded: &[u8]) -> Result<Vec<u8>, String> {
    if !start.is_multiple_of(RANGE_BYTES) {
        return Err("Invalid range".into());
    }
    verified_part(root, size, start, RANGE_BYTES, encoded)
}

/// Verify up to `len` bytes, fewer at the end of the file.
pub(crate) fn verified_part(root: &Hash, size: u64, start: u64, len: u64, encoded: &[u8]) -> Result<Vec<u8>, String> {
    use bao_tree::io::{sync::DecodeResponseIter, BaoContentItem};
    if size > crate::protocol::MAX_FILE_SIZE
        || encoded.len() > MAX_ENCODED
        || !start.is_multiple_of(CHUNK)
        || start >= size
    {
        return Err("Invalid range".into());
    }
    let len = (size - start).min(len);
    let ranges = ranges_for(start, len);
    let mut input = encoded;
    let mut bytes = Vec::with_capacity(len as usize);
    for item in DecodeResponseIter::new((*root).into(), tree_for(size), &mut input, &ranges) {
        if let BaoContentItem::Leaf(leaf) = item.map_err(crate::protocol::err)? {
            if leaf.offset != start + bytes.len() as u64 {
                return Err("Invalid range offset".into());
            }
            bytes.extend_from_slice(&leaf.data);
        }
    }
    if !input.is_empty() || bytes.len() as u64 != len {
        return Err("Range length mismatch".into());
    }
    Ok(bytes)
}

fn decode_into<W: positioned_io::WriteAt>(
    target: &mut W,
    outboard: &mut PreOrderOutboard<Vec<u8>>,
    root: &Hash,
    start: u64,
    len: u64,
    encoded: Vec<u8>,
) -> Result<(), FetchError> {
    if encoded.len() > MAX_ENCODED {
        return Err(corrupt("range reply exceeds maximum size"));
    }
    decode_ranges(Cursor::new(encoded), &ranges_for(start, len), target, outboard).map_err(|e| {
        corrupt(format!("range {start}..{} of {} failed verification: {e}", start + len, hex::encode(root)))
    })
}

impl RangeSource for FileStore {
    fn fetch_range(&mut self, root: &Hash, start: u64, size: u64) -> Result<Vec<u8>, FetchError> {
        self.encode_range(root, start, size.saturating_sub(start).min(RANGE_BYTES))?.ok_or(FetchError::NotFound(*root))
    }
    fn fetch_whole(&mut self, root: &Hash) -> Result<(u64, Vec<u8>), FetchError> {
        self.encode_whole(root)?.ok_or(FetchError::NotFound(*root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> FileStore {
        let dir = std::env::temp_dir().join(format!("nova-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        FileStore::open(&dir).unwrap()
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn roots_are_plain_blake3_hashes() {
        let store = temp_store("roots");
        for len in [0usize, 1, 1023, 1024, 16 * 1024, 16 * 1024 + 1, 300_000, 2 * 1024 * 1024 + 5] {
            let data = pattern(len);
            let (root, size) = store.import_bytes(&data).unwrap();
            assert_eq!(size, len as u64);
            assert_eq!(root, *blake3::hash(&data).as_bytes(), "len {len}");
            assert!(store.has(&root));
            assert_eq!(fs::read(store.path(&root)).unwrap(), data);
            assert_eq!(store.size(&root).unwrap(), Some(size));
            assert_eq!(store.get(&root).unwrap().unwrap(), data);
            assert_eq!(store.outboard_path(&root).is_file(), len > BLOCK_SIZE.bytes(), "len {len}");
        }
        assert!(!store.has(&[9u8; 32]));
        assert!(store.encode_range(&[9u8; 32], 0, 10).unwrap().is_none());
        let (big, _) = store.import_bytes(&pattern(100_000)).unwrap();
        fs::remove_file(store.outboard_path(&big)).unwrap();
        assert!(!store.has(&big));
    }

    #[test]
    fn small_strings_are_fetched_whole_by_hash() {
        let server = temp_store("whole-srv");
        let client = temp_store("whole-cli");
        let mut source = server.clone();
        for len in [0usize, 1, 5000, 16 * 1024, 16 * 1024 + 1, 700_000] {
            let data = pattern(len);
            let (root, _) = server.import_bytes(&data).unwrap();
            assert_eq!(client.fetch_small(&mut source, &root).unwrap(), data, "len {len}");
            assert!(client.has(&root));
            assert_eq!(client.fetch_small(&mut source, &root).unwrap(), data, "from local store");
        }
        let (big, _) = server.import_bytes(&pattern(MAX_WHOLE as usize + 1)).unwrap();
        assert!(matches!(client.fetch_small(&mut source, &big).unwrap_err(), FetchError::NotFound(_)));
        assert!(matches!(client.fetch_small(&mut source, &[3u8; 32]).unwrap_err(), FetchError::NotFound(_)));

        struct Liar(FileStore);
        impl RangeSource for Liar {
            fn fetch_range(&mut self, root: &Hash, start: u64, size: u64) -> Result<Vec<u8>, FetchError> {
                self.0.fetch_range(root, start, size)
            }
            fn fetch_whole(&mut self, root: &Hash) -> Result<(u64, Vec<u8>), FetchError> {
                let (size, mut encoded) = self.0.fetch_whole(root)?;
                if size == 5000 {
                    encoded[100] ^= 1;
                    Ok((size, encoded))
                } else {
                    Ok((size + 1, encoded))
                }
            }
        }
        let fresh = temp_store("whole-cli2");
        let mut liar = Liar(server.clone());
        for len in [1usize, 5000, 700_000] {
            let root = hash_bytes(&pattern(len));
            let err = fresh.fetch_small(&mut liar, &root).unwrap_err();
            assert!(matches!(err, FetchError::Corrupt(_)), "len {len}: {err}");
            assert!(!fresh.has(&root));
        }
    }

    #[test]
    fn ranges_round_trip_with_verification() {
        let server = temp_store("srv");
        let data = pattern(3 * 1024 * 1024 + 777);
        let (root, size) = server.import_bytes(&data).unwrap();

        let client = temp_store("cli");
        let mut last = 0;
        let mut source = server.clone();
        let path = client.fetch(&mut source, &root, size, &mut |n| last = n).unwrap();
        assert_eq!(last, size);
        assert_eq!(fs::read(&path).unwrap(), data);
        assert!(client.has(&root), "the client now holds the outboard too");
        assert_eq!(
            client.encode_range(&root, RANGE_BYTES, 4096).unwrap(),
            server.encode_range(&root, RANGE_BYTES, 4096).unwrap()
        );

        let (small, n) = server.import_bytes(b"tiny").unwrap();
        assert_eq!(client.fetch_to_vec(&mut source, &small, n, 1024).unwrap(), b"tiny");
        assert!(client.fetch_to_vec(&mut source, &small, n, 2).is_err());
        let (empty, n) = server.import_bytes(b"").unwrap();
        assert_eq!(client.fetch_to_vec(&mut source, &empty, n, 1024).unwrap(), b"");
        assert!(client.fetch(&mut source, &[7u8; 32], 0, &mut |_| {}).is_err(), "wrong root for empty");

        assert!(server.encode_range(&root, 1, 10).unwrap().is_none(), "unaligned start");
        assert!(server.encode_range(&root, 0, RANGE_BYTES + 1).unwrap().is_none(), "too long");
        assert!(server.encode_range(&root, size - 10, 20).unwrap().is_none(), "past the end");
    }

    #[test]
    fn tampered_and_wrong_size_ranges_are_rejected() {
        let server = temp_store("tamper-srv");
        let data = pattern(2 * 1024 * 1024 + 100);
        let (root, size) = server.import_bytes(&data).unwrap();

        struct Tampered(FileStore, u64);
        impl RangeSource for Tampered {
            fn fetch_range(&mut self, root: &Hash, start: u64, size: u64) -> Result<Vec<u8>, FetchError> {
                let mut encoded = self.0.fetch_range(root, start, size)?;
                if start == self.1 {
                    let i = encoded.len() / 2;
                    encoded[i] ^= 1;
                }
                Ok(encoded)
            }
            fn fetch_whole(&mut self, root: &Hash) -> Result<(u64, Vec<u8>), FetchError> {
                self.0.fetch_whole(root)
            }
        }
        let client = temp_store("tamper-cli");
        for bad_range in [0, RANGE_BYTES, 2 * RANGE_BYTES] {
            let mut source = Tampered(server.clone(), bad_range);
            let err = client.fetch(&mut source, &root, size, &mut |_| {}).unwrap_err();
            assert!(matches!(err, FetchError::Corrupt(_)), "{err}");
            assert!(!client.has(&root));
            assert!(fs::read_dir(client.dir.clone()).unwrap().next().is_none(), "no partial files left behind");
        }
        let mut source = server.clone();
        assert!(client.fetch(&mut source, &root, size - 1, &mut |_| {}).is_err());
        assert!(client.fetch(&mut source, &root, size + 1, &mut |_| {}).is_err());
        let err = client.fetch(&mut source, &[1u8; 32], 5, &mut |_| {}).unwrap_err();
        assert!(matches!(err, FetchError::NotFound(_)), "{err}");
    }
}
