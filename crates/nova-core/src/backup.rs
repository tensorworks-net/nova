//! Every key of a profile in one list, and the file that moves keys between devices.
use crate::{
    access::{self, Secret},
    files::{parse_hash, Hash},
    hello, identity, index,
    keys::{self, KdfParams, KeyFile, KeyInfo, KeyLock, Protection},
    keystore,
    protocol::err,
    write_lock, Nova,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::Path,
};
use zeroize::Zeroizing;

const FORMAT: &str = "nova-keys";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 16 << 20;
/// Index names from imported files, for keys whose index is not on this device yet.
const NOTES: &str = "key-names.json";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    Signing,
    Peering,
    Encryption,
}

impl KeyKind {
    /// How Nova uses this key, independently of how it is protected on disk.
    pub fn algorithm(self) -> &'static str {
        match self {
            Self::Signing => "Ed25519",
            Self::Peering => "Noise NNpsk0 (X25519, ChaChaPoly, BLAKE2s)",
            Self::Encryption => "XChaCha20-Poly1305 (metadata), XChaCha20 (files)",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KeyKind::Signing => "Signing",
            KeyKind::Peering => "Peering",
            KeyKind::Encryption => "Encryption",
        }
    }
}

/// A key without its secret.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct StoredKey {
    /// The kind and the public key or commitment.
    pub id: String,
    pub kind: KeyKind,
    /// Only signing keys have a name of their own.
    pub name: Option<String>,
    pub indexes: Vec<String>,
    /// Index rows on this device. Backups and key listings only carry names.
    #[serde(skip)]
    pub index_refs: Vec<(String, Option<String>)>,
    pub protection: Protection,
    pub readable: bool,
}

impl StoredKey {
    pub fn public(&self) -> &str {
        self.id.split_once(':').map_or("", |(_, public)| public)
    }

    pub fn title(&self) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None if self.indexes.is_empty() => "No index".into(),
            None => self.indexes.join(", "),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Entry {
    Signing {
        name: String,
        secret: Zeroizing<String>,
    },
    /// Still encrypted with its own passphrase.
    LockedSigning {
        file: KeyFile,
    },
    Peering {
        secret: Zeroizing<String>,
        #[serde(default)]
        indexes: Vec<String>,
    },
    Encryption {
        secret: Zeroizing<String>,
        #[serde(default)]
        indexes: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    kdf: KdfParams,
    nonce: String,
    data: String,
}

/// An exported file of keys.
#[derive(Serialize, Deserialize)]
pub struct KeyBackup {
    format: String,
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keys: Option<Vec<Entry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted: Option<Sealed>,
}

impl KeyBackup {
    pub fn read(path: &Path) -> Result<Self, String> {
        let mut bytes = Zeroizing::new(vec![]);
        File::open(path).and_then(|f| f.take(MAX_BYTES).read_to_end(&mut bytes)).map_err(err)?;
        let backup: Self = serde_json::from_slice(&bytes).map_err(|_| "This is not a Nova key file.")?;
        if backup.format != FORMAT || backup.keys.is_some() == backup.encrypted.is_some() {
            return Err("This is not a Nova key file.".into());
        }
        if backup.version != VERSION {
            return Err("This key file needs a newer version of Nova.".into());
        }
        Ok(backup)
    }

    pub fn encrypted(&self) -> bool {
        self.encrypted.is_some()
    }

    fn new(keys: Vec<Entry>, passphrase: Option<&str>) -> Result<Self, String> {
        let mut backup = Self { format: FORMAT.into(), version: VERSION, keys: None, encrypted: None };
        match passphrase.filter(|p| !p.is_empty()) {
            None => backup.keys = Some(keys),
            Some(passphrase) => {
                // The file may travel, so guessing costs more than for a key on this computer.
                let params = argon2::Params::new(64 << 10, 3, 1, Some(32)).map_err(err)?;
                let text = Zeroizing::new(serde_json::to_vec(&keys).map_err(err)?);
                let (data, nonce, kdf) = keys::encrypt(passphrase, &params, &text).map_err(err)?;
                backup.encrypted = Some(Sealed { kdf, nonce, data: hex::encode(data) });
            }
        }
        Ok(backup)
    }

    fn open(&self, passphrase: Option<&str>) -> Result<Vec<Entry>, String> {
        let Some(sealed) = &self.encrypted else { return Ok(self.keys.clone().unwrap_or_default()) };
        let passphrase = passphrase.filter(|p| !p.is_empty()).ok_or("This key file needs its passphrase.")?;
        let data = hex::decode(&sealed.data).map_err(|_| "This key file is damaged.")?;
        let text = keys::decrypt(passphrase, &sealed.kdf, &sealed.nonce, &data).map_err(|e| match e {
            keys::KeyError::WrongPassphrase => "The passphrase is wrong, or the file is damaged.".into(),
            e => err(e),
        })?;
        serde_json::from_slice(&text).map_err(|_| "This key file is damaged.".into())
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub struct ImportedKeys {
    pub added: usize,
    /// Keys that this device already had.
    pub present: usize,
}

/// A checked entry, ready to store.
enum Ready {
    Signing(String, ed25519_dalek::SigningKey),
    Locked(KeyFile),
    Peering(Secret, Vec<String>),
    Encryption(Secret, Vec<String>),
}

fn check(entry: Entry) -> Result<Ready, String> {
    let secret = |text: &str| Secret::parse(text).ok_or("This key file has a damaged key.");
    Ok(match entry {
        Entry::Signing { name, secret } => {
            keys::validate_name(&name).map_err(err)?;
            let bytes = Zeroizing::new(hex::decode(secret.as_str()).map_err(|_| "This key file has a damaged key.")?);
            Ready::Signing(name, keys::signing_key(&bytes).map_err(err)?)
        }
        Entry::LockedSigning { file } => {
            keys::validate_name(&file.name).map_err(err)?;
            if file.protection() != Protection::Passphrase || parse_hash(&file.public_key).is_none() {
                return Err("This key file has a damaged key.".into());
            }
            Ready::Locked(file)
        }
        Entry::Peering { secret: text, indexes } => Ready::Peering(secret(&text)?, indexes),
        Entry::Encryption { secret: text, indexes } => Ready::Encryption(secret(&text)?, indexes),
    })
}

fn id(kind: KeyKind, public: &str) -> String {
    format!("{}:{public}", kind.label().to_lowercase())
}

fn protection(path: &Path) -> Protection {
    if keystore::is_plain(path) {
        Protection::None
    } else {
        Protection::Keystore
    }
}

type Uses = BTreeMap<String, BTreeSet<(String, Option<String>)>>;

fn notes(profile: &Path) -> BTreeMap<String, Vec<String>> {
    fs::read(profile.join(NOTES)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

impl Nova {
    /// Encrypt stored keys with a master key that the operating system keeps.
    /// On failure, keys without a passphrase are stored as they are.
    pub fn use_keystore(&self) -> Result<(), String> {
        keystore::check_profile(&self.profile)?;
        keystore::activate(&crate::profile::root()?)?;
        self.upgrade_keys()
    }

    #[doc(hidden)]
    pub fn upgrade_keys(&self) -> Result<(), String> {
        let _lock = write_lock(&self.profile)?;
        keys::upgrade(&self.profile);
        identity::upgrade(&self.profile);
        access::upgrade(&self.profile);
        Ok(())
    }

    /// Whether the system keystore protects new keys, or why it does not.
    pub fn keystore(&self) -> Result<(), String> {
        keystore::status()
    }

    /// Whether this computer can ask with Windows Hello or Touch ID.
    pub fn hello_available(&self) -> bool {
        hello::available()
    }

    pub fn generate_locked_key(&self, name: &str, lock: KeyLock) -> Result<KeyInfo, String> {
        keys::generate(&self.profile, name, lock).map_err(err)
    }

    /// Change how a signing key is protected. The passphrase opens its current protection.
    pub fn protect_key(&self, name: &str, passphrase: Option<&str>, lock: KeyLock) -> Result<KeyInfo, String> {
        keys::relock(&self.profile, name, passphrase, lock).map_err(err)
    }

    fn uses(&self) -> Uses {
        let mut uses = Uses::new();
        let mut note = |kind, public: String, name: &str, root: Option<&str>| {
            uses.entry(id(kind, &public)).or_default().insert((name.to_owned(), root.map(str::to_owned)));
        };
        // Read own indexes from disk, because a group with an unreadable key does not open.
        for base in access::bases(&self.profile) {
            let realm = base.file_name().and_then(|n| parse_hash(n.to_str()?)).filter(|_| base != self.profile);
            for (local, path) in index::local_indexes(&base) {
                let Ok(meta) = index::meta(&path) else { continue };
                let publication = index::load_published(&base, &local);
                let root = publication.as_ref().map(|p| p.index_id.as_str());
                if let Some(mark) = realm {
                    note(KeyKind::Peering, hex::encode(mark), &meta.name, root);
                }
                if let Ok(Some(mark)) = meta.encryption_mark() {
                    note(KeyKind::Encryption, hex::encode(mark), &meta.name, root);
                }
                let policy = match &publication {
                    Some(published) => self
                        .publishing_policy(&local)
                        .ok()
                        .flatten()
                        .or_else(|| Some(crate::PublishingPolicy::single(published.signer.clone()))),
                    None => crate::authority::draft_policy(&path).ok().flatten(),
                };
                if let Some(policy) = policy {
                    for role in policy.roles() {
                        for key in &role.keys {
                            note(KeyKind::Signing, key.clone(), &meta.name, root);
                        }
                    }
                }
            }
            for known in index::known_indexes(&base).unwrap_or_default() {
                if let Some(mark) = realm {
                    note(KeyKind::Peering, hex::encode(mark), &known.name, Some(&known.index_id));
                }
                if let Some(mark) = self.marks(&known.index_id).ok().and_then(|(_, marks)| marks.encryption) {
                    note(KeyKind::Encryption, hex::encode(mark), &known.name, Some(&known.index_id));
                }
            }
        }
        for (id, names) in notes(&self.profile) {
            uses.entry(id).or_insert_with(|| names.into_iter().map(|name| (name, None)).collect());
        }
        uses
    }

    /// Every signing, peering and encryption key. Asks the user nothing.
    pub fn all_keys(&self) -> Result<Vec<StoredKey>, String> {
        let mut uses = self.uses();
        let mut all = self.stored_keys()?;
        for key in &mut all {
            key.index_refs = uses.remove(&key.id).unwrap_or_default().into_iter().collect();
            key.indexes = key.index_refs.iter().map(|(name, _)| name.clone()).collect();
            key.indexes.dedup();
        }
        all.sort_by_cached_key(|k| (k.kind, k.title().to_lowercase(), k.id.clone()));
        Ok(all)
    }

    /// How many keys this computer cannot read. Their indexes may be missing from every list.
    pub fn unreadable_keys(&self) -> usize {
        self.stored_keys().map_or(0, |keys| keys.iter().filter(|k| !k.readable).count())
    }

    pub fn check_service_keys(&self) -> Result<(), String> {
        identity::check_service_identity(&self.profile)?;
        if self.stored_keys()?.iter().any(|k| !k.readable) {
            return Err("Cannot start with unreadable keys".into());
        }
        Ok(())
    }

    fn stored_keys(&self) -> Result<Vec<StoredKey>, String> {
        let mut all = vec![];
        for key in keys::list(&self.profile).map_err(err)? {
            all.push(StoredKey {
                id: id(KeyKind::Signing, &key.public_key),
                kind: KeyKind::Signing,
                readable: keys::load(&self.profile, &key.name).is_ok_and(|file| keys::readable(&file)),
                name: Some(key.name),
                indexes: vec![],
                index_refs: vec![],
                protection: key.protection,
            });
        }
        let secret = |kind, mark: Hash, path: &Path, readable| StoredKey {
            id: id(kind, &hex::encode(mark)),
            kind,
            name: None,
            indexes: vec![],
            index_refs: vec![],
            protection: protection(path),
            readable,
        };
        for (mark, path) in access::realm_keys(&self.profile) {
            let readable = access::peering_key(path.parent().unwrap(), &mark).is_some();
            all.push(secret(KeyKind::Peering, mark, &path, readable));
        }
        // The same encryption key can be stored for several groups.
        let mut encryption = BTreeMap::<Hash, StoredKey>::new();
        for base in access::bases(&self.profile) {
            for (mark, path) in access::encryption_keys(&base) {
                let key = secret(KeyKind::Encryption, mark, &path, access::encryption_key(&base, &mark).is_some());
                encryption.entry(mark).and_modify(|k| k.readable |= key.readable).or_insert(key);
            }
        }
        all.extend(encryption.into_values());
        Ok(all)
    }

    /// The secret text of a peering or encryption key.
    pub fn key_text(&self, id: &str) -> Result<Zeroizing<String>, String> {
        let unreadable = "This key cannot be read on this computer.";
        let (kind, mark) = id.split_once(':').and_then(|(k, m)| Some((k, parse_hash(m)?))).ok_or("Unknown key")?;
        let keys = match kind {
            "peering" => crate::IndexKeys { peering: self.peering_secret(&mark), encryption: None },
            "encryption" => crate::IndexKeys { peering: None, encryption: self.encryption_secret(&mark) },
            _ => return Err("Signing keys can only be exported to a file.".into()),
        };
        keys.peering_text().or(keys.encryption_text()).ok_or_else(|| unreadable.into())
    }

    fn peering_secret(&self, mark: &Hash) -> Option<Secret> {
        let (_, path) = access::realm_keys(&self.profile).into_iter().find(|(m, _)| m == mark)?;
        access::peering_key(path.parent()?, mark)
    }

    fn encryption_secret(&self, mark: &Hash) -> Option<Secret> {
        access::bases(&self.profile).iter().find_map(|base| access::encryption_key(base, mark))
    }

    /// Write the chosen keys to a file. Keys behind Windows Hello ask the user.
    /// Keys with a passphrase stay encrypted with it. The peer identity is never included.
    pub fn export_keys(
        &self,
        path: &Path,
        ids: &[String],
        passphrase: Option<&str>,
        overwrite: bool,
    ) -> Result<usize, String> {
        let all = self.all_keys()?;
        if let Some(id) = ids.iter().find(|id| !all.iter().any(|k| k.id == **id)) {
            return Err(format!("Unknown key {id}"));
        }
        let mut entries = vec![];
        for key in all.into_iter().filter(|k| ids.contains(&k.id)) {
            let failed = |e: String| format!("{} key “{}”: {e}", key.kind.label(), key.title());
            let hex = |s: Secret| Zeroizing::new(hex::encode(s.bytes()));
            let missing = || failed("It cannot be read on this computer.".into());
            let mark = parse_hash(key.public()).ok_or("Unknown key")?;
            entries.push(match (key.kind, &key.name) {
                (KeyKind::Signing, Some(name)) => {
                    let file = keys::load(&self.profile, name).map_err(|e| failed(err(e)))?;
                    if file.protection() == Protection::Passphrase {
                        Entry::LockedSigning { file }
                    } else {
                        let opened = keys::open(&file, None).map_err(|e| failed(err(e)))?;
                        let secret = Zeroizing::new(hex::encode(Zeroizing::new(opened.to_bytes()).as_slice()));
                        Entry::Signing { name: name.clone(), secret }
                    }
                }
                (KeyKind::Peering, _) => {
                    let secret = self.peering_secret(&mark).map(hex).ok_or_else(missing)?;
                    Entry::Peering { secret, indexes: key.indexes.clone() }
                }
                _ => {
                    let secret = self.encryption_secret(&mark).map(hex).ok_or_else(missing)?;
                    Entry::Encryption { secret, indexes: key.indexes.clone() }
                }
            });
        }
        if entries.is_empty() {
            return Err("Choose at least one key.".into());
        }
        let count = entries.len();
        let backup = KeyBackup::new(entries, passphrase)?;
        let text = Zeroizing::new(serde_json::to_vec_pretty(&backup).map_err(err)?);
        keystore::replace(path, &text, overwrite)?;
        Ok(count)
    }

    /// Add the keys of a file. Keys already here stay as they are, unless they cannot be read.
    /// Without a keystore, `fallback` is the passphrase for signing keys. Empty stores them as they are.
    pub fn import_keys(
        &self,
        backup: &KeyBackup,
        passphrase: Option<&str>,
        fallback: Option<&str>,
    ) -> Result<ImportedKeys, String> {
        let ready = backup.open(passphrase)?.into_iter().map(check).collect::<Result<Vec<_>, _>>()?;
        let lock = match (keystore::status(), fallback) {
            (Ok(()), _) => KeyLock::Keystore,
            (Err(_), Some(passphrase)) => KeyLock::Passphrase(passphrase),
            (Err(e), None) if ready.iter().any(|k| matches!(k, Ready::Signing(..))) => {
                return Err(format!("This computer has no keystore to protect signing keys. {e}"));
            }
            _ => KeyLock::Keystore,
        };
        let mut result = ImportedKeys::default();
        let mut names = notes(&self.profile);
        let mut remember = |kind, mark: Hash, indexes: Vec<String>| {
            let indexes: Vec<_> = indexes.into_iter().filter(|n| index::validate_name(n).is_ok()).collect();
            if !indexes.is_empty() {
                names.insert(id(kind, &hex::encode(mark)), indexes);
            }
        };
        for key in ready {
            let added = match key {
                Ready::Signing(name, key) => {
                    let public = hex::encode(key.verifying_key().to_bytes());
                    self.import_signing(&name, &public, |name| keys::protect(name, &key, lock).map_err(err))?
                }
                Ready::Locked(file) => self.import_signing(&file.name, &file.public_key, |name| {
                    let mut file = file.clone();
                    file.name = name.into();
                    Ok(file)
                })?,
                Ready::Peering(key, indexes) => {
                    let mark = key.peering_mark();
                    remember(KeyKind::Peering, mark, indexes);
                    let missing = self.peering_secret(&mark).is_none();
                    if missing {
                        self.realms()?.enter(&key)?;
                    }
                    missing
                }
                Ready::Encryption(key, indexes) => {
                    let mark = key.encryption_mark();
                    remember(KeyKind::Encryption, mark, indexes);
                    let missing = self.encryption_secret(&mark).is_none();
                    // Any group can use a key that belongs to the profile.
                    access::save_encryption_key(&self.profile, &key)?;
                    missing
                }
            };
            if added {
                result.added += 1;
            } else {
                result.present += 1;
            }
        }
        keystore::replace(&self.profile.join(NOTES), &serde_json::to_vec(&names).map_err(err)?, true)?;
        Ok(result)
    }

    fn import_signing(
        &self,
        name: &str,
        public: &str,
        make: impl Fn(&str) -> Result<KeyFile, String>,
    ) -> Result<bool, String> {
        let _lock = write_lock(&self.profile)?;
        let have = keys::list(&self.profile).map_err(err)?;
        if let Some(same) = have.iter().find(|k| k.public_key == public) {
            if keys::load(&self.profile, &same.name).is_ok_and(|file| keys::readable(&file)) {
                return Ok(false);
            }
            keys::store(&self.profile, &make(&same.name)?, true).map_err(err)?;
            return Ok(true);
        }
        let name = name.trim();
        let taken = |name: &str| have.iter().any(|k| k.name.eq_ignore_ascii_case(name));
        let free = (1..)
            .map(|n| match n {
                1 => name.to_owned(),
                _ => {
                    let end = format!("-{n}");
                    format!("{}{end}", &name[..name.len().min(keys::MAX_NAME_LEN - end.len())])
                }
            })
            .find(|name| !taken(name))
            .unwrap();
        keys::store(&self.profile, &make(&free)?, false).map_err(err)?;
        Ok(true)
    }
}
