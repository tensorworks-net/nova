use crate::{
    access::Reader,
    entry::{FileManifest, Source},
    files::{hash_bytes, parse_hash, FileStore, Hash, RangeSource, RANGE_BYTES},
    index::{self, Manifest},
    merkle,
    query::Schema,
    FileEntry, Nova,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::path::Path;

pub const LEAF: usize = 128;
pub const MAX_DEPTH: usize = 32;
// Wire domains share a version independent of SQLite.
macro_rules! wire_version {
    ($v:literal) => {
        pub const FORMAT: u8 = $v;
        pub(crate) const DISCOVERY: &str = concat!("NOVA", stringify!($v));
        pub(crate) const SIGN_CONTEXT: &[u8] = concat!("nova-index-v", stringify!($v)).as_bytes();
        pub(crate) const PARTITIONS: &str = concat!("nova partitions v", stringify!($v));
        const METADATA: &str = concat!("nova metadata v", stringify!($v));
        const RANGE: &str = concat!("nova range v", stringify!($v));
        const BLOCK: &str = concat!("nova block v", stringify!($v));
    };
}
wire_version!(3);

pub const MAX_FILE_SIZE: u64 = (1 << 56) - 1;
const MAX_RECORD: usize = 65536;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub schema: Schema,
    pub semantics: crate::semantic::Profile,
    /// Minimum radix depth before subdivision.
    pub depth: u8,
    #[serde(skip)]
    pub reader: Reader,
    #[serde(skip)]
    pub native: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            semantics: Default::default(),
            schema: Schema::default(),
            depth: 1,
            reader: Reader::Plain,
            native: false,
        }
    }
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.depth > 6
            || self.schema.len() > 128
            || self
                .schema
                .keys()
                .any(|k| k.is_empty() || k.len() > 128 || matches!(k.as_str(), "name" | "id" | "size" | "added_at"))
        {
            return Err("Use depth 0–6 and up to 128 metadata fields. Prefix reserved names with fields.".into());
        }
        self.semantics.validate(&self.schema)?;
        if encode(self)?.len() > MAX_RECORD {
            return Err("Index metadata exceeds 64 KiB".into());
        }
        Ok(())
    }
    /// Whether an entry of this index can have these fields.
    pub fn check_fields(&self, fields: &serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
        serde_ipld_dagcbor::to_vec(&crate::entry::Fields(fields.clone())).map_err(err)?;
        let mut config = self.clone();
        let fields = config.bind_fields(None, fields)?;
        config.check_entry(&FileEntry { fields, ..Default::default() })
    }
    fn check_form(&self, m: &FileManifest) -> Result<(), String> {
        // Another index has no contents to encrypt or bridge.
        if m.is_index() {
            return Ok(());
        }
        let plain = m.files.as_ref().map_or(m.plain.is_some(), |f| f.plain.is_some());
        if self.reader.encrypted() != plain || (plain && m.root.is_none() && m.files.is_none()) {
            return Err("File record does not match the index's encryption setting".into());
        }
        if m.source.is_some() && (plain || self.native) {
            return Err("Private indexes cannot use bridged sources".into());
        }
        Ok(())
    }
    fn record(&self, store: &FileStore, f: &FileEntry) -> Result<(FileManifest, ByteBuf), String> {
        self.validate_file(f)?;
        let m = FileManifest::from_entry(f)?;
        self.check_form(&m)?;
        let data = self.reader.seal(m.encode())?;
        if data.len() > MAX_RECORD {
            return Err("File metadata exceeds 64 KiB".into());
        }
        Ok((m, put(store, &data)?))
    }
    pub(crate) fn validate_file(&self, f: &FileEntry) -> Result<(), String> {
        if f.size > MAX_FILE_SIZE || f.name.is_empty() || f.name.len() > 4096 || f.name.contains('\0') {
            return Err("Invalid file size or name".into());
        }
        self.check_entry(f).map_err(|e| format!("{}: {e}", f.name))?;
        let manifest = FileManifest::from_entry(f)?;
        manifest.validate().map_err(err)?;
        let block = manifest.encode();
        check_cbor(&block[1..])?;
        if block.len() > MAX_RECORD {
            return Err("File metadata exceeds 64 KiB".into());
        }
        Ok(())
    }
}
pub(crate) fn config(c: &Connection) -> Result<Config, String> {
    let data: Option<String> =
        c.query_row("SELECT value FROM meta WHERE key='config'", [], |r| r.get(0)).optional().map_err(err)?;
    let config: Config = data.map(|s| serde_json::from_str(&s)).transpose().map_err(err)?.unwrap_or_default();
    config.validate()?;
    Ok(config)
}
pub(crate) fn set_config(c: &Connection, config: &Config) -> Result<(), String> {
    c.execute("INSERT OR REPLACE INTO meta VALUES ('config',?)", [serde_json::to_string(config).map_err(err)?])
        .map_err(err)?;
    Ok(())
}
impl Nova {
    pub fn index_config(&self, id: &str) -> Result<Config, String> {
        let node = self.of(id);
        if index::is_local_index_id(id) {
            return config(&index::open_ro(&crate::local_index(&node.dir, id)?)?);
        }
        let k = index::known_index(&node.dir, id)?.ok_or("Unknown index")?;
        Ok(catalog(&node.files, &k.version)?.1)
    }
    pub fn configure(&self, id: &str, settings: &Config) -> Result<(), String> {
        settings.validate()?;
        let node = self.of(id);
        let _lock = crate::write_lock(&node.dir)?;
        let c = index::open_rw(&crate::local_index(&node.dir, id)?)?;
        let mut stmt = c.prepare(crate::search::COLUMNS).map_err(err)?;
        for row in stmt.query_map([], index::file_row).map_err(err)? {
            let file = row.map_err(err)?;
            settings.check_entry(&file).map_err(|e| format!("{}: {e}", file.name))?;
        }
        set_config(&c, settings)
    }
    pub fn set_fields(
        &self,
        id: &str,
        file: u64,
        fields: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let node = self.of(id);
        let _lock = crate::write_lock(&node.dir)?;
        let mut c = index::open_rw(&crate::local_index(&node.dir, id)?)?;
        let mut f = self.file(id, file)?.file;
        let tx = c.transaction().map_err(err)?;
        let mut config = config(&tx)?;
        f.fields = config.bind_fields(Some(&tx), &fields)?;
        config.validate_file(&f)?;
        tx.execute(
            "UPDATE files SET fields=? WHERE id=?",
            rusqlite::params![serde_json::to_string(&f.fields).map_err(err)?, file as i64],
        )
        .map_err(err)?;
        tx.commit().map_err(err)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Link {
    pub root: ByteBuf,
    pub count: u64,
}
impl Link {
    pub fn hash(&self) -> Result<Hash, String> {
        hash(&self.root)
    }
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Directory {
    pub format: u8,
    pub schema: ByteBuf,
    pub metadata: Link,
    pub content: Link,
    pub external_only: u64,
    pub bridged: u64,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Child {
    pub digit: u8,
    pub link: Link,
}
/// Provider hints are excluded from the block address.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Block {
    pub algorithm: String,
    pub digest: ByteBuf,
    pub size: u64,
}
pub const MAX_BLOCK: u64 = 64 * 1024 * 1024;
impl Block {
    pub fn address(&self) -> Result<Hash, String> {
        let n = self.algorithm.len();
        if !(1..=24).contains(&n)
            || !self.algorithm.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !(1..=64).contains(&self.digest.len())
            || !(1..=MAX_BLOCK).contains(&self.size)
            || matches!(self.algorithm.as_str(), "sha1" if self.digest.len()!=20)
            || matches!(self.algorithm.as_str(), "blake3" if self.digest.len()!=32)
            || (self.algorithm == merkle::ALGORITHM && !merkle::valid(&self.digest, self.size))
        {
            return Err("Invalid block reference".into());
        }
        Ok(blake3::derive_key(BLOCK, &encode(self)?))
    }
    pub fn supported(&self) -> bool {
        matches!(self.algorithm.as_str(), "sha1" | "blake3" | merkle::ALGORITHM)
    }
    pub fn verifies(&self, data: &[u8]) -> bool {
        use sha1::Digest;
        data.len() as u64 == self.size
            && match self.algorithm.as_str() {
                merkle::ALGORITHM => merkle::verifies(&self.digest, data),
                "blake3" => hash_bytes(data) == self.digest.as_slice(),
                "sha1" => &sha1::Sha1::digest(data)[..] == self.digest.as_slice(),
                _ => false,
            }
    }
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    File { id: u64, added_at: u64, manifest: ByteBuf },
    Range { root: ByteBuf, size: u64, start: u64 },
    Block { block: Block, hint: ByteBuf, hint_size: u64, ordinal: u64 },
}
pub fn file_key(id: u64) -> String {
    hex::encode(blake3::derive_key(METADATA, &id.to_be_bytes()))
}
pub fn range_key(root: &Hash, start: u64) -> String {
    let mut h = blake3::Hasher::new_derive_key(RANGE);
    h.update(root);
    h.update(&start.to_be_bytes());
    h.finalize().to_hex().to_string()
}
impl Item {
    pub fn key(&self) -> Result<String, String> {
        match self {
            Self::File { id, .. } => Ok(file_key(*id)),
            Self::Block { block, .. } => Ok(hex::encode(block.address()?)),
            Self::Range { root, start, .. } => Ok(range_key(&hash(root)?, *start)),
        }
    }
    pub fn object(&self) -> Result<String, String> {
        match self {
            Self::File { manifest, .. } => Ok(hex::encode(hash(manifest)?)),
            Self::Block { .. } => Ok(format!("p{}", self.key()?)),
            Self::Range { .. } => Ok(format!("r{}", self.key()?)),
        }
    }
    pub(crate) fn check(&self, bytes: &[u8], config: &Config) -> Result<(), String> {
        if config.reader.readable() {
            return self.read(bytes, config).map(|_| ());
        }
        let Self::File { manifest, .. } = self else { return Err("Expected a file".into()) };
        if bytes.len() > MAX_RECORD || hash_bytes(bytes) != hash(manifest)? {
            return Err("Wrong file manifest".into());
        }
        Ok(())
    }
    pub(crate) fn read(&self, bytes: &[u8], config: &Config) -> Result<FileEntry, String> {
        let Self::File { id, added_at, manifest } = self else { return Err("Expected a file".into()) };
        if bytes.len() > MAX_RECORD || hash_bytes(bytes) != hash(manifest)? {
            return Err("Wrong file manifest".into());
        }
        let m = FileManifest::decode(&config.reader.open(bytes)?).map_err(err)?;
        config.check_form(&m)?;
        let r = m.to_new_file().map_err(err)?;
        let f = FileEntry {
            id: *id,
            name: r.name,
            added_at: *added_at,
            fields: r.fields,
            size: r.size,
            plain: r.plain.map(hex::encode),
            root: r.root.map(hex::encode),
            source: r.source.map(|s| s.to_json()),
            files: r.files,
            path: None,
        };
        if f.size > MAX_FILE_SIZE || f.name.is_empty() || f.name.len() > 4096 || f.name.contains('\0') {
            return Err("Bad file record".into());
        }
        config.check_entry(&f)?;
        Ok(f)
    }
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Node {
    Branch(Vec<Child>),
    Leaf(Vec<Item>),
}
pub fn valid_prefix(p: &str) -> bool {
    p.len() <= MAX_DEPTH && p.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}
pub fn hash(b: &[u8]) -> Result<Hash, String> {
    b.try_into().map_err(|_| "Expected a 32-byte hash".into())
}
pub(crate) fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
pub fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>, String> {
    serde_ipld_dagcbor::to_vec(v).map_err(err)
}
// Bound nesting and lengths before deserializing untrusted input.
pub(crate) fn check_cbor(data: &[u8]) -> Result<(), String> {
    fn item(buf: &mut &[u8], depth: usize) -> Option<()> {
        let (&head, rest) = buf.split_first()?;
        *buf = rest;
        let len = match head & 31 {
            n @ 0..=23 => u64::from(n),
            n @ 24..=27 => {
                let (bytes, rest) = buf.split_at_checked(1 << (n - 24))?;
                *buf = rest;
                bytes.iter().fold(0u64, |n, b| n << 8 | u64::from(*b))
            }
            _ => return None,
        };
        match head >> 5 {
            2 | 3 => *buf = buf.get(usize::try_from(len).ok()?..)?,
            4..=6 => {
                let children = match head >> 5 {
                    5 => len.checked_mul(2)?,
                    6 => 1,
                    _ => len,
                };
                if depth >= 32 || children > buf.len() as u64 {
                    return None;
                }
                for _ in 0..children {
                    item(buf, depth + 1)?
                }
            }
            _ => {}
        }
        Some(())
    }
    let mut buf = data;
    if data.len() > 65536 || item(&mut buf, 0).is_none() || !buf.is_empty() {
        return Err("Invalid, oversized or too deeply nested CBOR".into());
    }
    Ok(())
}
pub fn decode<T: DeserializeOwned + Serialize>(bytes: &[u8]) -> Result<T, String> {
    check_cbor(bytes)?;
    let data: T = serde_ipld_dagcbor::from_slice(bytes).map_err(err)?;
    if encode(&data)? != bytes {
        return Err("Noncanonical protocol object".into());
    }
    Ok(data)
}
pub fn node(data: &[u8], link: &Link, prefix: &str, content: bool) -> Result<Node, String> {
    if !valid_prefix(prefix) || hash_bytes(data) != link.hash()? || data.len() > 32768 {
        return Err("Invalid partition".into());
    }
    let n = decode(data)?;
    match &n {
        Node::Branch(children) => {
            if prefix.len() >= MAX_DEPTH || children.is_empty() || children.len() > 16 {
                return Err("Invalid tree depth or fanout".into());
            }
            let mut count = 0u64;
            let mut last = None;
            for child in children {
                child.link.hash()?;
                if child.digit > 15 || last >= Some(child.digit) || child.link.count == 0 {
                    return Err("Bad partition child".into());
                }
                count = count.checked_add(child.link.count).ok_or("Partition count overflow")?;
                last = Some(child.digit);
            }
            if count != link.count {
                return Err("Partition count mismatch".into());
            }
        }
        Node::Leaf(items) => {
            if items.len() > LEAF || items.len() as u64 != link.count {
                return Err("Invalid shard length".into());
            }
            let mut last = String::new();
            for item in items {
                match item {
                    Item::File { id, added_at, manifest }
                        if !content && *id > 0 && *id <= i64::MAX as u64 && *added_at <= i64::MAX as u64 =>
                    {
                        hash(manifest)?;
                    }
                    Item::Range { root, size, start }
                        if content && start < size && *size <= MAX_FILE_SIZE && start.is_multiple_of(RANGE_BYTES) =>
                    {
                        hash(root)?;
                    }
                    Item::Block { hint, hint_size, .. } if content && (1..=65536).contains(hint_size) => {
                        hash(hint)?;
                    }
                    _ => return Err("Invalid item in partition".into()),
                }
                let key = item.key()?;
                if key <= last || !key.starts_with(prefix) {
                    return Err("Duplicate, misplaced or unsorted item".into());
                }
                last = key;
            }
        }
    }
    Ok(n)
}
pub(crate) fn put(store: &FileStore, data: &[u8]) -> Result<ByteBuf, String> {
    let h = hash_bytes(data);
    if !store.has(&h) {
        store.import_bytes(data).map_err(err)?;
    }
    Ok(ByteBuf::from(h.to_vec()))
}
struct Builder<'a> {
    store: &'a FileStore,
    sort: Connection,
    config: Config,
    external: u64,
    bridged: u64,
    adapters: crate::bridges::Publisher,
}
impl<'a> Builder<'a> {
    fn new(store: &'a FileStore, config: Config) -> Result<Self, String> {
        let sort = Connection::open("").map_err(err)?;
        sort.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; CREATE TABLE spool(k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID; BEGIN").map_err(err)?;
        Ok(Self { store, sort, config, external: 0, bridged: 0, adapters: Default::default() })
    }
    fn insert(sort: &Connection, domain: &str, item: Item) -> Result<(), String> {
        let k = format!("{domain}{}", item.key()?);
        sort.prepare_cached("INSERT OR IGNORE INTO spool VALUES(?,?)")
            .map_err(err)?
            .execute(rusqlite::params![k, encode(&item)?])
            .map_err(err)?;
        Ok(())
    }
    fn ranges(&self, root: &ByteBuf, size: u64) -> Result<(), String> {
        for start in (0..size).step_by(RANGE_BYTES as usize) {
            Self::insert(&self.sort, "c", Item::Range { root: root.clone(), size, start })?;
        }
        Ok(())
    }
    fn folder(&self, f: &FileEntry) -> Result<Vec<crate::FolderFile>, String> {
        crate::folder::open(self.store, &mut self.store.clone(), &self.config.reader, f)
            .map_err(|e| format!("{}: {e}", f.name))
    }
    fn push(&mut self, f: FileEntry) -> Result<(), String> {
        let (m, manifest) = self.config.record(self.store, &f)?;
        Self::insert(&self.sort, "m", Item::File { id: f.id, added_at: f.added_at, manifest })?;
        if let Some(Source::Usenet(mirrors) | Source::Mirrors(mirrors)) = &m.source {
            for map in &mirrors.maps {
                self.ranges(&map.root, map.size)?;
            }
        }
        if let Some(t) = m.source.as_ref().and_then(Source::torrent).filter(|_| m.root.is_some() || m.files.is_some()) {
            self.ranges(&t.info_root, t.info_size)?;
        }
        let mut foreign = vec![];
        if let Some(list) = &m.files {
            self.ranges(&list.root, list.size)?;
            for file in self.folder(&f)? {
                match &file.root {
                    Some(root) => self.ranges(root, file.size)?,
                    None => foreign.push((file.file, file.size)),
                }
            }
        } else if let Some(root) = &m.root {
            self.ranges(root, f.size)?;
        } else if !m.is_index() {
            let file = match &m.source {
                Some(Source::Torrent(t) | Source::TorrentV2(t)) => t.file,
                _ => None,
            };
            foreign.push((file, f.size));
        }
        let mut covered = true;
        for (file, size) in &foreign {
            let emit = |item| Self::insert(&self.sort, "c", item);
            covered &= self.adapters.publish(self.store, m.source.as_ref(), *file, *size, emit)?;
        }
        if !covered {
            self.external += 1;
        } else if !foreign.is_empty() {
            self.bridged += 1;
        }
        Ok(())
    }
    fn tree(&self, p: &str) -> Result<Option<Link>, String> {
        let items = {
            let mut stmt =
                self.sort.prepare_cached("SELECT v FROM spool WHERE k>=? AND k<? ORDER BY k LIMIT ?").map_err(err)?;
            let rows = stmt
                .query_map(rusqlite::params![p, format!("{p}g"), LEAF as i64 + 1], |r| r.get::<_, Vec<u8>>(0))
                .map_err(err)?;
            rows.map(|r| decode::<Item>(&r.map_err(err)?)).collect::<Result<Vec<_>, String>>()?
        };
        if items.is_empty() && p.len() > 1 {
            return Ok(None);
        }
        let (value, count) = if !items.is_empty()
            && (items.len() > LEAF || p.len() <= self.config.depth as usize || encode(&items)?.len() + 8 > 32768)
        {
            if p.len() > MAX_DEPTH {
                return Err("Hash partition too deep".into());
            }
            let mut children = vec![];
            let mut count = 0;
            for digit in 0..16 {
                if let Some(link) = self.tree(&format!("{p}{digit:x}"))? {
                    count += link.count;
                    children.push(Child { digit, link });
                }
            }
            (Node::Branch(children), count)
        } else {
            let n = items.len() as u64;
            (Node::Leaf(items), n)
        };
        Ok(Some(Link { root: put(self.store, &encode(&value)?)?, count }))
    }
    fn finish(self) -> Result<(Hash, u64), String> {
        let d = Directory {
            format: FORMAT,
            schema: put(self.store, &self.config.reader.seal(encode(&self.config)?)?)?,
            metadata: self.tree("m")?.unwrap(),
            content: self.tree("c")?.unwrap(),
            external_only: self.external,
            bridged: self.bridged,
        };
        if d.metadata.count > index::MAX_INDEX_FILES {
            return Err("Index too large".into());
        }
        Ok((hash(&put(self.store, &encode(&d)?)?)?, d.metadata.count))
    }
}
pub(crate) mod incremental;
#[cfg(test)]
pub(crate) fn publish(store: &FileStore, path: &Path) -> Result<(Hash, u64), String> {
    incremental::publish(store, path)
}

fn rebuild(store: &FileStore, c: &Connection, config: Config) -> Result<(Hash, u64), String> {
    let mut b = Builder::new(store, config)?;
    let mut stmt = c.prepare(crate::search::COLUMNS).map_err(err)?;
    for row in stmt.query_map([], index::file_row).map_err(err)? {
        b.push(row.map_err(err)?)?
    }
    b.finish()
}
#[cfg(test)]
pub(crate) fn build_index(store: &FileStore, files: &[Option<FileManifest>]) -> Result<(Hash, u64), String> {
    let mut b = Builder::new(store, Config::default())?;
    for (i, f) in files.iter().enumerate() {
        if let Some(m) = f {
            let r = m.to_new_file().map_err(err)?;
            b.push(FileEntry {
                id: i as u64 + 1,
                name: r.name,
                root: r.root.map(hex::encode),
                size: r.size,
                plain: r.plain.map(hex::encode),
                added_at: 1,
                fields: r.fields,
                source: r.source.map(|s| s.to_json()),
                files: r.files,
                path: None,
            })?;
        }
    }
    b.finish()
}
pub(crate) fn header(
    source: &mut dyn RangeSource,
    store: &FileStore,
    m: &Manifest,
) -> Result<(Directory, Config), String> {
    m.verify()?;
    store.admits(m)?;
    let d: Directory = decode(&store.fetch_small(source, &m.directory_hash()?).map_err(err)?)?;
    d.metadata.hash()?;
    d.content.hash()?;
    if d.format != FORMAT
        || d.metadata.count != m.count
        || d.external_only > m.count
        || d.bridged > m.count - d.external_only
        || d.content.count > 1 << 52
    {
        return Err("Inconsistent signed directory".into());
    }
    // Storage-only peers retain the encrypted schema for other readers.
    let schema = store.fetch_small(source, &hash(&d.schema)?).map_err(err)?;
    let reader = crate::access::reader(store.base(), m.marks()?.encryption.as_ref());
    let mut config = if reader.readable() { decode(&reader.open(&schema)?)? } else { Config::default() };
    config.validate()?;
    config.reader = reader;
    config.native = store.peering.is_some();
    if (config.native || config.reader.encrypted()) && (d.bridged > 0 || d.external_only > 0) {
        return Err("Private indexes cannot use bridged sources".into());
    }
    Ok((d, config))
}
pub(crate) fn catalog(store: &FileStore, version: &str) -> Result<(Directory, Config), String> {
    let mut local = store.clone();
    let bytes = store.fetch_small(&mut local, &parse_hash(version).ok_or("Bad version")?).map_err(err)?;
    header(&mut local, store, &Manifest::decode(&bytes)?)
}
pub(crate) fn walk_metadata(
    source: &mut dyn RangeSource,
    store: &FileStore,
    config: &Config,
    link: &Link,
    prefix: &str,
    visit: &mut dyn FnMut(FileEntry) -> Result<(), String>,
) -> Result<(), String> {
    if link.count == 0 {
        return Ok(());
    }
    let data = store.fetch_small(source, &link.hash()?).map_err(err)?;
    let children = match node(&data, link, prefix, false)? {
        Node::Branch(children) => children,
        Node::Leaf(items) => {
            source.expect(manifests(&items)?);
            return visit_leaf(source, store, config, items, visit);
        }
    };
    source.expect(children.iter().map(|child| child.link.hash()).collect::<Result<_, _>>()?);
    let mut nodes = vec![];
    for child in children {
        let prefix = format!("{prefix}{:x}", child.digit);
        let data = store.fetch_small(source, &child.link.hash()?).map_err(err)?;
        nodes.push((node(&data, &child.link, &prefix, false)?, child.link, prefix));
    }
    // Leaves next to each other are read together.
    let mut nodes = nodes.into_iter().peekable();
    while let Some((node, link, prefix)) = nodes.next() {
        let Node::Leaf(items) = node else {
            walk_metadata(source, store, config, &link, &prefix, visit)?;
            continue;
        };
        let mut leaves = vec![items];
        while let Some((Node::Leaf(items), ..)) = nodes.next_if(|(node, ..)| matches!(node, Node::Leaf(_))) {
            leaves.push(items);
        }
        source.expect(leaves.iter().map(|items| manifests(items)).collect::<Result<Vec<_>, _>>()?.concat());
        for items in leaves {
            visit_leaf(source, store, config, items, visit)?;
        }
    }
    Ok(())
}

fn visit_leaf(
    source: &mut dyn RangeSource,
    store: &FileStore,
    config: &Config,
    items: Vec<Item>,
    visit: &mut dyn FnMut(FileEntry) -> Result<(), String>,
) -> Result<(), String> {
    for item in items {
        let Item::File { manifest, .. } = &item else { unreachable!() };
        let bytes = store.fetch_small(source, &hash(manifest)?).map_err(err)?;
        visit(item.read(&bytes, config)?)?;
    }
    Ok(())
}

/// The records of a leaf.
pub(crate) fn manifests(items: &[Item]) -> Result<Vec<Hash>, String> {
    let manifest = |item: &Item| match item {
        Item::File { manifest, .. } => Some(hash(manifest)),
        _ => None,
    };
    items.iter().filter_map(manifest).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_private_index_cannot_point_its_readers_at_a_bridge() {
        let open = Config::default();
        let private = Config { native: true, ..Config::default() };
        let form = |plain: bool, source: bool, folder: bool| {
            let hash = || ByteBuf::from(vec![0; 32]);
            let mut m = FileManifest::new("x", &[0; 32], 1, &Default::default());
            m.source = source.then(|| Source::Unknown { kind: "x".into() });
            let plain = plain.then(hash);
            if folder {
                m.root = None;
                m.files = Some(crate::entry::FileList { root: hash(), size: 1, count: 1, plain, words: String::new() });
            } else {
                m.plain = plain;
            }
            m
        };
        for folder in [false, true] {
            assert!(open.check_form(&form(false, true, folder)).is_ok());
            assert!(private.check_form(&form(false, false, folder)).is_ok());
            for config in [&private, &Config { reader: Reader::Sealed, ..Config::default() }] {
                assert!(config.check_form(&form(config.reader.encrypted(), true, folder)).is_err());
            }
            assert!(open.check_form(&form(true, false, folder)).is_err());
        }
    }
    #[test]
    fn adaptive_prefix_path_is_independently_verifiable() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::open(&dir.path().join("files")).unwrap();
        let mut b = Builder::new(&store, Config::default()).unwrap();
        for i in 1..=2300 {
            b.push(FileEntry {
                id: i,
                name: format!("f{}", i % 7),
                root: Some(hex::encode(hash_bytes(&[]))),
                added_at: 2,
                ..Default::default()
            })
            .unwrap();
        }
        let (h, count) = b.finish().unwrap();
        assert_eq!(count, 2300);
        let d: Directory = decode(&store.get(&h).unwrap().unwrap()).unwrap();
        let mut link = d.metadata;
        let mut prefix = String::new();
        let mut accesses = 0;
        loop {
            let bytes = store.get(&link.hash().unwrap()).unwrap().unwrap();
            accesses += 1;
            let mut wrong = link.clone();
            wrong.count += 1;
            assert!(node(&bytes, &wrong, &prefix, false).is_err());
            let mut damaged = bytes.clone();
            damaged[0] ^= 1;
            assert!(node(&damaged, &link, &prefix, false).is_err());
            match node(&bytes, &link, &prefix, false).unwrap() {
                Node::Branch(children) => {
                    let part = children.into_iter().max_by_key(|c| c.link.count).unwrap();
                    prefix.push_str(&format!("{:x}", part.digit));
                    link = part.link;
                }
                Node::Leaf(items) => {
                    assert!((3..=5).contains(&accesses));
                    assert!(items.len() <= LEAF);
                    assert!(node(&bytes, &link, &prefix, true).is_err());
                    assert!(node(&bytes, &link, &format!("{prefix}0"), false).is_err());
                    break;
                }
            }
        }
    }
}
