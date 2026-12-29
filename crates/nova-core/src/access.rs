//! Peering controls delivery. Encryption controls reading.

use crate::{
    extensions,
    files::{parse_hash, FileStore, Hash, RANGE_BYTES},
    index::{self, Manifest},
    keystore,
    protocol::err,
    Nova,
};
use chacha20::{
    cipher::{KeyIvInit, StreamCipher, StreamCipherSeek},
    XChaCha20,
};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305,
};
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const PEERING: &str = "nova-peer-";
const READING: &str = "nova-read-";
const INVITE: &str = "nova-invite-";
const REALMS: &str = "private";
const REALM_KEY: &str = "peering.key";
const KEYS: &str = "index-keys";
const PAD: usize = 256;
const NONCE: usize = 24;

/// Use random keys. Commitments permit offline password guesses.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Zeroizing<[u8; 32]>);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    pub fn generate() -> Self {
        let mut key = Zeroizing::new([0; 32]);
        OsRng.fill_bytes(&mut *key);
        Self(key)
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut key = Zeroizing::new([0; 32]);
        hex::decode_to_slice(text, &mut *key).ok()?;
        Some(Self(key))
    }

    pub(crate) fn derive(&self, context: &str) -> Secret {
        Secret(Zeroizing::new(blake3::derive_key(context, self.bytes())))
    }

    pub(crate) fn peering_mark(&self) -> Hash {
        blake3::derive_key("nova peering commitment v1", self.bytes())
    }

    pub(crate) fn encryption_mark(&self) -> Hash {
        blake3::derive_key("nova encryption commitment v1", self.bytes())
    }

    fn text(&self, prefix: &str) -> Zeroizing<String> {
        let hex = Zeroizing::new(hex::encode(self.bytes()));
        Zeroizing::new([prefix, hex.as_str()].concat())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexKeys {
    pub peering: Option<Secret>,
    pub encryption: Option<Secret>,
}

impl IndexKeys {
    pub fn parse_peering(text: &str) -> Result<Secret, String> {
        Self::parse(text, PEERING, "peering")
    }

    pub fn parse_encryption(text: &str) -> Result<Secret, String> {
        Self::parse(text, READING, "encryption")
    }

    fn parse(text: &str, prefix: &str, kind: &str) -> Result<Secret, String> {
        let text = text.trim();
        Secret::parse(text.strip_prefix(prefix).unwrap_or(text))
            .ok_or_else(|| format!("That is not a Nova {kind} key."))
    }

    pub fn peering_text(&self) -> Option<Zeroizing<String>> {
        self.peering.as_ref().map(|k| k.text(PEERING))
    }

    pub fn encryption_text(&self) -> Option<Zeroizing<String>> {
        self.encryption.as_ref().map(|k| k.text(READING))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Invite {
    pub version: Hash,
    pub keys: IndexKeys,
}

impl Invite {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let Some(body) = text.strip_prefix(INVITE) else {
            let linked =
                crate::parse_url(text).map(|(id, _)| id).or_else(|| crate::parse_version_url(text).map(|(v, _)| v));
            let version = parse_hash(linked.as_deref().unwrap_or(text))
                .ok_or("Use an invite, a Nova URL or an index ID of 64 hex characters.")?;
            return Ok(Self { version, keys: IndexKeys::default() });
        };
        let damaged = "This invite is incomplete or damaged. Copy the whole text again.";
        let (body, sum) = body.rsplit_once('-').ok_or(damaged)?;
        if checksum(body) != sum {
            return Err(damaged.into());
        }
        let mut parts = body.split('-');
        let version = parts.next().and_then(parse_hash).ok_or(damaged)?;
        let mut keys = IndexKeys::default();
        for part in parts {
            let (slot, value) = match part.split_at_checked(1) {
                Some(("p", value)) => (&mut keys.peering, value),
                Some(("e", value)) => (&mut keys.encryption, value),
                _ => return Err(damaged.into()),
            };
            if slot.replace(Secret::parse(value).ok_or(damaged)?).is_some() {
                return Err(damaged.into());
            }
        }
        Ok(Self { version, keys })
    }

    fn text(&self) -> Zeroizing<String> {
        let mut body = Zeroizing::new(hex::encode(self.version));
        for (tag, key) in [("p", &self.keys.peering), ("e", &self.keys.encryption)] {
            if let Some(key) = key {
                // Preallocate to avoid leaving key copies in discarded buffers.
                let part = key.text(tag);
                let mut next = Zeroizing::new(String::with_capacity(body.len() + part.len() + 1));
                next.push_str(&body);
                next.push('-');
                next.push_str(&part);
                body = next;
            }
        }
        Zeroizing::new([INVITE, body.as_str(), "-", &checksum(&body)].concat())
    }
}

fn checksum(body: &str) -> String {
    hex::encode(&blake3::derive_key("nova invite checksum v1", body.as_bytes())[..4])
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub peering: Option<Hash>,
    pub encryption: Option<Hash>,
}

#[derive(Clone, Debug, Default)]
pub enum Reader {
    #[default]
    Plain,
    Sealed,
    Key(Cipher),
}

pub(crate) const NO_KEY: &str = "This index is encrypted and its encryption key is not on this device.";

impl Reader {
    pub(crate) fn encrypted(&self) -> bool {
        !matches!(self, Self::Plain)
    }
    pub(crate) fn readable(&self) -> bool {
        !matches!(self, Self::Sealed)
    }
    pub(crate) fn seal(&self, data: Vec<u8>) -> Result<Vec<u8>, String> {
        match self {
            Self::Plain => Ok(data),
            Self::Sealed => Err(NO_KEY.into()),
            Self::Key(cipher) => cipher.seal(&data),
        }
    }
    pub(crate) fn open<'a>(&self, data: &'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, String> {
        match self {
            Self::Plain => Ok(data.into()),
            Self::Sealed => Err(NO_KEY.into()),
            Self::Key(cipher) => cipher.open(data).map(Into::into),
        }
    }
}

/// Deterministic sealing preserves unchanged object IDs.
#[derive(Clone, Debug)]
pub struct Cipher {
    records: Secret,
    nonces: Secret,
    files: Secret,
}

impl Cipher {
    pub(crate) fn new(key: &Secret) -> Self {
        Self {
            records: key.derive("nova encrypted record v1"),
            nonces: key.derive("nova encrypted record nonce v1"),
            files: key.derive("nova encrypted file v1"),
        }
    }

    fn seal(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        let mut padded = Vec::with_capacity((data.len() + 4).next_multiple_of(PAD));
        padded.extend_from_slice(&(data.len() as u32).to_be_bytes());
        padded.extend_from_slice(data);
        padded.resize(padded.len().next_multiple_of(PAD), 0);
        let nonce: [u8; NONCE] =
            blake3::keyed_hash(self.nonces.bytes(), &padded).as_bytes()[..NONCE].try_into().unwrap();
        let body = XChaCha20Poly1305::new(self.records.bytes().into())
            .encrypt((&nonce).into(), padded.as_slice())
            .map_err(|_| "Cannot encrypt this record")?;
        Ok([nonce.as_slice(), &body].concat())
    }

    fn open(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        let bad = "Encrypted record does not match this index's key";
        let (nonce, body) = data.split_at_checked(NONCE).ok_or(bad)?;
        let mut data =
            XChaCha20Poly1305::new(self.records.bytes().into()).decrypt(nonce.into(), body).map_err(|_| bad)?;
        let len = data.get(..4).map(|b| u32::from_be_bytes(b.try_into().unwrap()) as usize).ok_or(bad)?;
        if data.len() != (len + 4).next_multiple_of(PAD) || data[len + 4..].iter().any(|b| *b != 0) {
            return Err(bad.into());
        }
        data.truncate(len + 4);
        data.drain(..4);
        Ok(data)
    }

    fn content(&self, plain: &Hash) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(*blake3::keyed_hash(self.files.bytes(), plain).as_bytes())
    }

    fn stream(
        &self,
        plain: &Hash,
        mut input: impl Read,
        out: &mut impl Write,
        sealing: bool,
    ) -> io::Result<(Hash, u64)> {
        let key = self.content(plain);
        let mut hash = blake3::Hasher::new();
        let mut buf = Zeroizing::new(vec![0; RANGE_BYTES as usize]);
        let mut total = 0;
        for range in 0u64.. {
            let mut n = 0;
            while n < buf.len() {
                match input.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                    Err(e) => return Err(e),
                }
            }
            if n == 0 {
                break;
            }
            let mut nonce = [0; NONCE];
            nonce[..8].copy_from_slice(&range.to_be_bytes());
            let data = &mut buf[..n];
            if sealing {
                hash.update(data);
            }
            XChaCha20::new((&*key).into(), (&nonce).into()).apply_keystream(data);
            if !sealing {
                hash.update(data);
            }
            out.write_all(data)?;
            total += n as u64;
            if n < buf.len() {
                break;
            }
        }
        Ok((*hash.finalize().as_bytes(), total))
    }

    /// Decrypt bytes from the middle of a file. Their proof covers the encrypted form.
    pub(crate) fn open_part(&self, plain: &Hash, start: u64, data: &mut [u8]) {
        let key = self.content(plain);
        let mut done = 0;
        while done < data.len() {
            let at = start + done as u64;
            let n = data.len().min(done + (RANGE_BYTES - at % RANGE_BYTES) as usize);
            let mut nonce = [0; NONCE];
            nonce[..8].copy_from_slice(&(at / RANGE_BYTES).to_be_bytes());
            let mut stream = XChaCha20::new((&*key).into(), (&nonce).into());
            stream.seek(at % RANGE_BYTES);
            stream.apply_keystream(&mut data[done..n]);
            done = n;
        }
    }

    pub(crate) fn seal_file(&self, source: &Path, out: &mut impl Write) -> io::Result<Hash> {
        let plain = *blake3::Hasher::new().update_reader(fs::File::open(source)?)?.finalize().as_bytes();
        let (written, _) = self.stream(&plain, fs::File::open(source)?, out, true)?;
        // Abort if the input changed between hashing and encryption.
        if written != plain {
            return Err(io::Error::other("The file changed while it was being added. Try again."));
        }
        Ok(plain)
    }

    pub(crate) fn open_file(&self, plain: &Hash, sealed: impl Read, out: &mut impl Write) -> Result<(), String> {
        let (hash, _) = self.stream(plain, sealed, out, false).map_err(err)?;
        if hash != *plain {
            return Err("The decrypted file does not match its signed hash.".into());
        }
        Ok(())
    }
}

fn write_secret(path: &Path, role: &str, key: &Secret) -> Result<(), String> {
    if read_secret(path, role).as_ref() == Some(key) {
        return Ok(());
    }
    keystore::write(path, role, key.bytes())
}

pub(crate) fn read_secret(path: &Path, role: &str) -> Option<Secret> {
    keystore::read(path, role).ok().map(Secret)
}

fn key_path(base: &Path, mark: &Hash) -> PathBuf {
    base.join(KEYS).join(format!("{}.key", hex::encode(mark)))
}

/// Imported keys belong to the profile, whichever group uses them.
pub(crate) fn encryption_key(base: &Path, mark: &Hash) -> Option<Secret> {
    let read =
        |base: &Path| read_secret(&key_path(base, mark), keystore::ENCRYPTION).filter(|k| k.encryption_mark() == *mark);
    read(base).or_else(|| Some(profile(base)).filter(|p| *p != base).and_then(read))
}

pub(crate) fn peering_key(dir: &Path, mark: &Hash) -> Option<Secret> {
    read_secret(&dir.join(REALM_KEY), keystore::PEERING).filter(|k| k.peering_mark() == *mark)
}

/// Peering keys by their public mark.
pub(crate) fn realm_keys(profile: &Path) -> Vec<(Hash, PathBuf)> {
    realm_dirs(profile).into_iter().map(|(mark, dir)| (mark, dir.join(REALM_KEY))).collect()
}

/// Encryption keys in one folder by their public mark.
pub(crate) fn encryption_keys(base: &Path) -> Vec<(Hash, PathBuf)> {
    let files = fs::read_dir(base.join(KEYS)).into_iter().flatten().flatten();
    files.filter_map(|e| Some((parse_hash(e.file_name().to_str()?.strip_suffix(".key")?)?, e.path()))).collect()
}

/// Encrypt the keys that earlier versions stored as they are.
pub(crate) fn upgrade(profile: &Path) {
    for (_, path) in realm_keys(profile) {
        keystore::upgrade(&path, keystore::PEERING);
    }
    for (_, path) in bases(profile).iter().flat_map(|base| encryption_keys(base)) {
        keystore::upgrade(&path, keystore::ENCRYPTION);
    }
}

pub(crate) fn save_encryption_key(base: &Path, key: &Secret) -> Result<Hash, String> {
    let mark = key.encryption_mark();
    write_secret(&key_path(base, &mark), keystore::ENCRYPTION, key)?;
    Ok(mark)
}

pub(crate) fn opens(key: &Secret, mark: &Hash) -> bool {
    key.encryption_mark() == *mark
}

/// A background inventory must never prompt for a key.
pub(crate) fn local_reader(base: &Path, mark: Option<&Hash>) -> Reader {
    if let Some(mark) = mark {
        if keystore::status().is_err() {
            for dir in [base, profile(base)] {
                let path = key_path(dir, mark);
                if keystore::is_plain(&path) {
                    if let Some(key) = read_secret(&path, keystore::ENCRYPTION).filter(|k| k.encryption_mark() == *mark)
                    {
                        return Reader::Key(Cipher::new(&key));
                    }
                }
            }
            return Reader::Sealed;
        }
    }
    reader(base, mark)
}

pub(crate) fn reader(base: &Path, mark: Option<&Hash>) -> Reader {
    match mark {
        None => Reader::Plain,
        Some(mark) => encryption_key(base, mark).map_or(Reader::Sealed, |key| Reader::Key(Cipher::new(&key))),
    }
}

pub(crate) fn profile(base: &Path) -> &Path {
    if base.join(REALM_KEY).is_file() {
        if let Some(parent) = base.parent().filter(|p| p.file_name().is_some_and(|n| n == REALMS)) {
            return parent.parent().unwrap_or(base);
        }
    }
    base
}

/// Unreadable settings default to private peers only.
pub(crate) fn private_only(base: &Path) -> bool {
    extensions::load(profile(base)).map_or(true, |s| s.private_peers_only)
}

pub(crate) fn bases(base: &Path) -> Vec<PathBuf> {
    let profile = profile(base);
    let mut list = vec![profile.to_owned()];
    list.extend(realm_dirs(profile).into_iter().map(|(_, dir)| dir));
    list
}

fn realm_dirs(profile: &Path) -> Vec<(Hash, PathBuf)> {
    let mut dirs: Vec<_> = fs::read_dir(profile.join(REALMS))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let id = parse_hash(e.file_name().to_str()?)?;
            let dir = e.path();
            (!dir.is_symlink() && dir.join(REALM_KEY).is_file()).then_some((id, dir))
        })
        .collect();
    dirs.sort_unstable();
    dirs
}

type Open = (Option<Instant>, BTreeMap<Hash, FileStore>);

pub(crate) struct Realms {
    profile: PathBuf,
    open: Mutex<Open>,
    discovery: OnceLock<Weak<crate::discovery::Discovery>>,
}

impl Realms {
    pub fn new(profile: PathBuf) -> Self {
        Self { profile, open: Mutex::default(), discovery: OnceLock::new() }
    }

    pub fn attach(&self, discovery: Weak<crate::discovery::Discovery>) {
        let open = self.open.lock().unwrap();
        for store in open.1.values() {
            let _ = store.routes.discovery.set(discovery.clone());
        }
        let _ = self.discovery.set(discovery);
    }

    pub fn snapshot(&self) -> Vec<FileStore> {
        self.open.lock().unwrap().1.values().cloned().collect()
    }

    /// Other processes can add stores.
    pub fn list(&self) -> Vec<FileStore> {
        let mut open = self.open.lock().unwrap();
        if open.0.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            let found = realm_dirs(&self.profile);
            open.1.retain(|id, _| found.iter().any(|(x, _)| x == id));
            for (id, dir) in found {
                if open.1.contains_key(&id) {
                    continue;
                }
                if let Some(store) = peering_key(&dir, &id).and_then(|k| self.store(&dir, k).ok()) {
                    open.1.insert(id, store);
                }
            }
            open.0 = Some(Instant::now());
        }
        open.1.values().cloned().collect()
    }

    fn store(&self, dir: &Path, key: Secret) -> Result<FileStore, String> {
        let store = FileStore::private(&dir.join("files"), key).map_err(err)?;
        if let Some(d) = self.discovery.get() {
            let _ = store.routes.discovery.set(d.clone());
        }
        Ok(store)
    }

    pub fn enter(&self, key: &Secret) -> Result<(FileStore, bool), String> {
        let id = key.peering_mark();
        let _lock = crate::write_lock(&self.profile)?;
        let mut open = self.open.lock().unwrap();
        let dir = self.profile.join(REALMS).join(hex::encode(id));
        let created = !dir.join(REALM_KEY).is_file();
        // This also replaces a key that this computer can no longer read.
        write_secret(&dir.join(REALM_KEY), keystore::PEERING, key)?;
        if let Some(store) = open.1.get(&id) {
            return Ok((store.clone(), false));
        }
        let store = self.store(&dir, key.clone())?;
        open.1.insert(id, store.clone());
        Ok((store, created))
    }

    pub fn discard(&self, store: &FileStore) {
        let base = store.base();
        let used = !index::local_indexes(base).is_empty() || index::known_indexes(base).map_or(true, |k| !k.is_empty());
        if used || !base.starts_with(self.profile.join(REALMS)) {
            return;
        }
        self.open.lock().unwrap().1.retain(|_, s| s.base() != base);
        let _ = fs::remove_dir_all(base);
    }
}

pub(crate) fn alias(peering: Option<&Secret>, hash: &Hash) -> Hash {
    match peering {
        None => *hash,
        Some(key) => *blake3::keyed_hash(key.derive("nova private topic v1").bytes(), hash).as_bytes(),
    }
}

impl FileStore {
    pub(crate) fn realm(&self) -> Option<Hash> {
        self.peering.as_ref().map(Secret::peering_mark)
    }

    /// Scope network identifiers to the peering key.
    pub(crate) fn alias(&self, hash: &Hash) -> Hash {
        alias(self.peering.as_ref(), hash)
    }

    pub(crate) fn admits(&self, m: &Manifest) -> Result<(), String> {
        match (m.marks()?.peering, self.realm()) {
            (a, b) if a == b => Ok(()),
            (Some(_), _) => Err("This index is private. Use an invite that includes its peering key.".into()),
            (None, _) => Err("This index is public and cannot be shared under a peering key.".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct IndexAccess {
    pub peered: bool,
    pub encrypted: bool,
    pub readable: bool,
}

impl Nova {
    pub fn create_private_index(&self, name: &str, keys: &IndexKeys) -> Result<crate::IndexSummary, String> {
        self.create_index_with_policy(name, keys, None)
    }

    pub fn create_index_with_policy(
        &self,
        name: &str,
        keys: &IndexKeys,
        mut policy: Option<crate::PublishingPolicy>,
    ) -> Result<crate::IndexSummary, String> {
        index::validate_name(name)?;
        if let Some(p) = &mut policy {
            p.normalize()?;
        }
        let Some(key) = &keys.peering else { return self.create_here(name, keys.encryption.as_ref(), policy.as_ref()) };
        let (store, created) = self.realms()?.enter(key)?;
        let node = self.view(store);
        let result = node.create_here(name, keys.encryption.as_ref(), policy.as_ref());
        if created && result.is_err() {
            self.realms()?.discard(&node.files);
        }
        result
    }

    pub(crate) fn marks(&self, id: &str) -> Result<(Nova, Marks), String> {
        let node = self.of(id);
        let marks = if index::is_local_index_id(id) {
            let meta = index::meta(&crate::local_index(&node.dir, id)?)?;
            Marks { peering: node.files.realm(), encryption: meta.encryption_mark()? }
        } else {
            let known = index::known_index(&node.dir, id)?.ok_or("Unknown index")?;
            let version = parse_hash(&known.version).ok_or("Bad version")?;
            let bytes = node.files.get(&version).map_err(err)?.ok_or("That version is not stored")?;
            Manifest::decode(&bytes)?.marks()?
        };
        Ok((node, marks))
    }

    pub fn index_access(&self, id: &str) -> Result<IndexAccess, String> {
        let (node, marks) = self.marks(id)?;
        Ok(IndexAccess {
            peered: marks.peering.is_some(),
            encrypted: marks.encryption.is_some(),
            readable: marks.encryption.is_none_or(|m| encryption_key(&node.dir, &m).is_some()),
        })
    }

    /// Includes secret keys. Store backups securely.
    pub fn index_keys(&self, id: &str) -> Result<IndexKeys, String> {
        let (node, marks) = self.marks(id)?;
        Ok(IndexKeys {
            peering: node.files.peering.clone(),
            encryption: marks.encryption.and_then(|m| encryption_key(&node.dir, &m)),
        })
    }

    /// Set reading to false for a storage-only invite.
    pub fn invite(&self, id: &str, reading: bool) -> Result<Zeroizing<String>, String> {
        let node = self.of(id);
        let version = if index::is_local_index_id(id) {
            index::load_published(&node.dir, id).ok_or("Publish the index before inviting anyone.")?.id
        } else {
            index::known_index(&node.dir, id)?.ok_or("Unknown index")?.version
        };
        let mut keys = self.index_keys(id)?;
        if !reading {
            keys.encryption = None;
        } else if keys.encryption.is_none() && self.index_access(id)?.encrypted {
            return Err(NO_KEY.into());
        }
        Ok(Invite { version: parse_hash(&version).ok_or("Bad version")?, keys }.text())
    }

    pub fn private_peers_only(&self) -> Result<bool, String> {
        Ok(extensions::load(&self.profile)?.private_peers_only)
    }

    pub fn set_private_peers_only(&self, enabled: bool) -> Result<(), String> {
        let estimate = {
            let _lock = crate::write_lock(&self.profile)?;
            let mut settings = extensions::load(&self.profile)?;
            settings.private_peers_only = enabled;
            extensions::save(&self.profile, &settings)?;
            settings.estimate_peers
        };
        if let Some(n) = &self.network {
            n.discovery.population.enable(estimate && !enabled);
            n.discovery.forget_peers();
        }
        if enabled {
            self.stop_bridge();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
