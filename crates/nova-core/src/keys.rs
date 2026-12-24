use crate::{hello, keystore};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const KEYS_DIR: &str = "keys";
const FORMAT_VERSION: u32 = 1;
const ALGORITHM: &str = "ed25519";
const CIPHER: &str = "xchacha20poly1305";
const KDF: &str = "argon2id";
pub const MAX_NAME_LEN: usize = 40;

/// Stands in for the passphrase settings of a key that the system keystore or a confirmation locks. Macs use the same marks.
const KEYSTORE: &str = "keystore";
const HELLO: &str = "windows-hello";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    /// Stored as it is.
    None,
    Passphrase,
    Keystore,
    /// Windows Hello, or Touch ID on a Mac, asks the user before each use.
    Hello,
}

/// How to protect a signing key.
#[derive(Clone, Copy)]
pub enum KeyLock<'a> {
    /// The system keystore if Nova uses it, otherwise nothing.
    Keystore,
    Passphrase(&'a str),
    Hello,
}

#[derive(Clone, Serialize, PartialEq)]
pub struct KeyInfo {
    pub name: String,
    pub algorithm: String,
    pub public_key: String,
    pub protection: Protection,
    pub path: String,
}

#[derive(Debug)]
pub enum KeyError {
    Io(std::io::Error),
    Format(String),
    InvalidName(String),
    NotFound(String),
    WrongPassphrase,
    Locked(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::Io(e) => write!(f, "{e}"),
            KeyError::Format(msg) => write!(f, "invalid key file: {msg}"),
            KeyError::InvalidName(msg) => write!(f, "invalid key name: {msg}"),
            KeyError::NotFound(name) => write!(f, "no key named {name:?}"),
            KeyError::WrongPassphrase => write!(f, "wrong passphrase"),
            KeyError::Locked(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl From<std::io::Error> for KeyError {
    fn from(e: std::io::Error) -> Self {
        KeyError::Io(e)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct KdfParams {
    salt: String,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct KeyFile {
    version: u32,
    #[serde(default)]
    pub name: String,
    algorithm: String,
    pub public_key: String,
    secret_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cipher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf_params: Option<KdfParams>,
}

impl KeyFile {
    pub fn protection(&self) -> Protection {
        match (&self.cipher, self.kdf.as_deref()) {
            (None, _) => Protection::None,
            (_, Some(KEYSTORE)) => Protection::Keystore,
            (_, Some(HELLO)) => Protection::Hello,
            _ => Protection::Passphrase,
        }
    }

    fn info(&self, path: &Path) -> KeyInfo {
        KeyInfo {
            name: self.name.clone(),
            algorithm: self.algorithm.clone(),
            public_key: self.public_key.clone(),
            protection: self.protection(),
            path: path.display().to_string(),
        }
    }
}

/// Key names become filenames.
pub fn validate_name(name: &str) -> Result<(), KeyError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(KeyError::InvalidName("name is empty".into()));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(KeyError::InvalidName(format!("name is longer than {MAX_NAME_LEN} characters")));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_') {
        return Err(KeyError::InvalidName("use only letters, digits, spaces, '-' and '_'".into()));
    }
    Ok(())
}

fn keys_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(KEYS_DIR)
}

fn key_path(data_dir: &Path, name: &str) -> PathBuf {
    keys_dir(data_dir).join(format!("{}.json", name.trim()))
}

pub fn generate(data_dir: &Path, name: &str, lock: KeyLock) -> Result<KeyInfo, KeyError> {
    validate_name(name)?;
    if key_path(data_dir, name).exists() {
        return Err(taken().into());
    }
    let key = SigningKey::generate(&mut OsRng);
    store(data_dir, &protect(name, &key, lock)?, false)
}

/// Encrypt with a new salt and nonce.
pub(crate) fn encrypt(
    passphrase: &str,
    params: &Params,
    secret: &[u8],
) -> Result<(Vec<u8>, String, KdfParams), KeyError> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = derive_key(passphrase, &salt, params)?;
    let (ciphertext, nonce) = encrypt_with(&key, secret);
    let kdf_params = KdfParams {
        salt: hex::encode(salt),
        m_cost: params.m_cost(),
        t_cost: params.t_cost(),
        p_cost: params.p_cost(),
    };
    Ok((ciphertext, nonce, kdf_params))
}

fn encrypt_with(key: &[u8; 32], secret: &[u8]) -> (Vec<u8>, String) {
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ciphertext = XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(&nonce), secret)
        .expect("a message within the cipher's limit");
    (ciphertext, hex::encode(nonce))
}

pub(crate) fn decrypt(
    passphrase: &str,
    kdf_params: &KdfParams,
    nonce: &str,
    ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>, KeyError> {
    // The file chooses these, so limit what opening it can cost.
    if kdf_params.m_cost > 1 << 20 || kdf_params.t_cost > 16 || kdf_params.p_cost > 16 {
        return Err(KeyError::Format("the passphrase settings are too costly".into()));
    }
    let params = Params::new(kdf_params.m_cost, kdf_params.t_cost, kdf_params.p_cost, Some(32))
        .map_err(|e| KeyError::Format(e.to_string()))?;
    let key = derive_key(passphrase, &unhex(&kdf_params.salt)?, &params)?;
    decrypt_with(&key, nonce, ciphertext)?.ok_or(KeyError::WrongPassphrase)
}

fn decrypt_with(key: &[u8; 32], nonce: &str, ciphertext: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, KeyError> {
    let nonce = unhex(nonce)?;
    if nonce.len() != 24 {
        return Err(KeyError::Format("nonce must be 24 bytes".into()));
    }
    Ok(XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(&nonce), ciphertext).ok().map(Zeroizing::new))
}

fn unhex(text: &str) -> Result<Vec<u8>, KeyError> {
    hex::decode(text).map_err(|e| KeyError::Format(e.to_string()))
}

pub(crate) fn protect(name: &str, key: &SigningKey, lock: KeyLock) -> Result<KeyFile, KeyError> {
    let secret = Zeroizing::new(key.to_bytes());
    let mut file = KeyFile {
        version: FORMAT_VERSION,
        name: name.trim().into(),
        algorithm: ALGORITHM.into(),
        public_key: hex::encode(key.verifying_key().to_bytes()),
        secret_key: String::new(),
        cipher: Some(CIPHER.into()),
        nonce: None,
        kdf: None,
        kdf_params: None,
    };
    match lock {
        KeyLock::Passphrase(passphrase) if !passphrase.is_empty() => {
            let (ciphertext, nonce, params) = encrypt(passphrase, &Params::default(), &*secret)?;
            file.secret_key = hex::encode(ciphertext);
            (file.nonce, file.kdf, file.kdf_params) = (Some(nonce), Some(KDF.into()), Some(params));
        }
        KeyLock::Hello => {
            let mut salt = [0u8; 32];
            OsRng.fill_bytes(&mut salt);
            let lock = hello::create(&file.public_key, &salt).map_err(KeyError::Locked)?;
            let (ciphertext, nonce) = encrypt_with(&lock, &*secret);
            file.secret_key = hex::encode(ciphertext);
            (file.nonce, file.kdf) = (Some(nonce), Some(HELLO.into()));
            file.kdf_params = Some(KdfParams { salt: hex::encode(salt), m_cost: 0, t_cost: 0, p_cost: 0 });
        }
        _ => match keystore::seal(keystore::SIGNING, &*secret) {
            Some(sealed) => {
                file.secret_key = hex::encode(sealed);
                file.kdf = Some(KEYSTORE.into());
            }
            None => {
                file.secret_key = hex::encode(*secret);
                file.cipher = None;
            }
        },
    }
    Ok(file)
}

fn taken() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::AlreadyExists, "A signing key with this name already exists.")
}

pub(crate) fn store(data_dir: &Path, file: &KeyFile, overwrite: bool) -> Result<KeyInfo, KeyError> {
    validate_name(&file.name)?;
    fs::create_dir_all(keys_dir(data_dir))?;
    let path = key_path(data_dir, &file.name);
    write_private(&path, &serde_json::to_vec_pretty(file).expect("serializable"), overwrite)?;
    Ok(file.info(&path))
}

/// Change how a key is protected. The passphrase opens its current protection.
pub fn relock(data_dir: &Path, name: &str, passphrase: Option<&str>, lock: KeyLock) -> Result<KeyInfo, KeyError> {
    let key = unlock(data_dir, name, passphrase)?;
    let before = load(data_dir, name)?;
    let info = store(data_dir, &protect(name, &key, lock)?, true)?;
    if before.protection() == Protection::Hello && info.protection != Protection::Hello {
        hello::remove(&info.public_key);
    }
    Ok(info)
}

/// Encrypt the keys that were stored as they are.
pub(crate) fn upgrade(data_dir: &Path) {
    for key in list(data_dir).unwrap_or_default().iter().filter(|k| k.protection == Protection::None) {
        let _ = relock(data_dir, &key.name, None, KeyLock::Keystore);
    }
}

/// Whether the key can be opened, without asking the user anything.
pub(crate) fn readable(file: &KeyFile) -> bool {
    match file.protection() {
        Protection::Keystore => {
            unhex(&file.secret_key).is_ok_and(|bytes| keystore::unseal(keystore::SIGNING, &bytes).is_ok())
        }
        Protection::Hello => hello::exists(&file.public_key),
        _ => true,
    }
}

pub(crate) fn load(data_dir: &Path, name: &str) -> Result<KeyFile, KeyError> {
    validate_name(name)?;
    match read_file(&key_path(data_dir, name)) {
        Err(KeyError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(KeyError::NotFound(name.trim().into())),
        file => file,
    }
}

pub fn list(data_dir: &Path) -> Result<Vec<KeyInfo>, KeyError> {
    let dir = keys_dir(data_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut keys = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(file) = read_file(&path) {
            keys.push(file.info(&path));
        }
    }
    keys.sort_by_key(|key| key.name.to_lowercase());
    Ok(keys)
}

pub fn unlock(data_dir: &Path, name: &str, passphrase: Option<&str>) -> Result<SigningKey, KeyError> {
    open(&load(data_dir, name)?, passphrase)
}

pub(crate) fn open(file: &KeyFile, passphrase: Option<&str>) -> Result<SigningKey, KeyError> {
    let bytes = Zeroizing::new(unhex(&file.secret_key)?);
    let params = || file.kdf_params.as_ref().ok_or_else(|| KeyError::Format("missing kdf params".into()));
    let nonce = || file.nonce.as_deref().ok_or_else(|| KeyError::Format("missing nonce".into()));
    let secret = match file.protection() {
        Protection::None => bytes,
        Protection::Passphrase => {
            let passphrase = passphrase.filter(|p| !p.is_empty()).ok_or(KeyError::WrongPassphrase)?;
            decrypt(passphrase, params()?, nonce()?, &bytes)?
        }
        Protection::Keystore => Zeroizing::new(
            keystore::unseal(keystore::SIGNING, &bytes).map_err(|e| KeyError::Locked(e.to_string()))?.to_vec(),
        ),
        Protection::Hello => {
            let lock = hello::unlock(&file.public_key, &unhex(&params()?.salt)?).map_err(KeyError::Locked)?;
            decrypt_with(&lock, nonce()?, &bytes)?.ok_or_else(|| {
                KeyError::Locked(format!("{} cannot open this key. Import a backup of your keys.", hello::NAME))
            })?
        }
    };
    let key = signing_key(&secret)?;
    if hex::encode(key.verifying_key().to_bytes()) != file.public_key {
        return Err(KeyError::Format("public key does not match secret key".into()));
    }
    Ok(key)
}

pub(crate) fn signing_key(secret: &[u8]) -> Result<SigningKey, KeyError> {
    let secret = <&[u8; 32]>::try_from(secret).map_err(|_| KeyError::Format("secret key must be 32 bytes".into()))?;
    Ok(SigningKey::from_bytes(secret))
}

fn derive_key(passphrase: &str, salt: &[u8], params: &Params) -> Result<Zeroizing<[u8; 32]>, KeyError> {
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params.clone())
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|e| KeyError::Format(e.to_string()))?;
    Ok(key)
}

fn read_file(path: &Path) -> Result<KeyFile, KeyError> {
    let bytes = fs::read(path)?;
    let mut file: KeyFile = serde_json::from_slice(&bytes).map_err(|e| KeyError::Format(e.to_string()))?;
    if file.version != FORMAT_VERSION {
        return Err(KeyError::Format(format!("unsupported version {}", file.version)));
    }
    if file.algorithm != ALGORITHM {
        return Err(KeyError::Format(format!("unsupported algorithm {}", file.algorithm)));
    }
    if file.name.is_empty() {
        file.name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unnamed").to_string();
    }
    Ok(file)
}

fn write_private(path: &Path, contents: &[u8], overwrite: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().expect("keys directory"))?;
    tmp.write_all(contents)?;
    tmp.as_file().sync_all()?;
    if overwrite {
        tmp.persist(path)?;
        return Ok(());
    }
    tmp.persist_noclobber(path).map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            taken()
        } else {
            e.error
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, Verifier};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nova-keys-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn no_keys_yet() {
        let dir = temp_dir("none");
        assert!(list(&dir).unwrap().is_empty());
        assert!(matches!(unlock(&dir, "x", None), Err(KeyError::NotFound(_))));
    }

    #[test]
    fn unprotected_key_round_trips() {
        let dir = temp_dir("plain");
        let info = generate(&dir, "work", KeyLock::Keystore).unwrap();
        assert_eq!(info.protection, Protection::None);
        assert_eq!(info.name, "work");
        assert_eq!(info.public_key.len(), 64);

        let listed = list(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].public_key, info.public_key);
        assert!(listed[0].protection == Protection::None);

        let key = unlock(&dir, "work", None).unwrap();
        assert_eq!(hex::encode(key.verifying_key().to_bytes()), info.public_key);
        let sig = key.sign(b"hello");
        assert!(key.verifying_key().verify(b"hello", &sig).is_ok());
    }

    #[test]
    fn empty_passphrase_means_unprotected() {
        let dir = temp_dir("empty");
        let info = generate(&dir, "k", KeyLock::Passphrase("")).unwrap();
        assert_eq!(info.protection, Protection::None);
    }

    #[test]
    fn protected_key_requires_passphrase() {
        let dir = temp_dir("protected");
        let info = generate(&dir, "secure", KeyLock::Passphrase("correct horse")).unwrap();
        assert_eq!(info.protection, Protection::Passphrase);

        let contents = fs::read_to_string(key_path(&dir, "secure")).unwrap();
        assert!(contents.contains("argon2id"));
        assert!(contents.contains("xchacha20poly1305"));

        let key = unlock(&dir, "secure", Some("correct horse")).unwrap();
        assert_eq!(hex::encode(key.verifying_key().to_bytes()), info.public_key);

        assert!(matches!(unlock(&dir, "secure", Some("wrong")), Err(KeyError::WrongPassphrase)));
        assert!(matches!(unlock(&dir, "secure", None), Err(KeyError::WrongPassphrase)));
    }

    #[test]
    fn multiple_keys_listed_by_name() {
        let dir = temp_dir("multi");
        generate(&dir, "zeta", KeyLock::Keystore).unwrap();
        generate(&dir, "Alpha", KeyLock::Passphrase("pw")).unwrap();
        let names: Vec<_> = list(&dir).unwrap().into_iter().map(|k| k.name).collect();
        assert_eq!(names, vec!["Alpha", "zeta"]);
    }

    #[test]
    fn names_are_validated() {
        let dir = temp_dir("names");
        assert!(matches!(generate(&dir, "", KeyLock::Keystore), Err(KeyError::InvalidName(_))));
        assert!(matches!(generate(&dir, "../evil", KeyLock::Keystore), Err(KeyError::InvalidName(_))));
        assert!(matches!(generate(&dir, "a/b", KeyLock::Keystore), Err(KeyError::InvalidName(_))));
        assert!(generate(&dir, "my key-2", KeyLock::Keystore).is_ok());
    }
}
