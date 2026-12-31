//! Encrypts key files with a master key that the operating system keeps for the user.
use crate::{protocol::err, APP_ID};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAGIC: &[u8; 4] = b"NVK1";
const ID: usize = 8;
const NONCE: usize = 24;
const HEAD: usize = MAGIC.len() + ID + NONCE;
/// How long a keystore failure is remembered, so that background reads do not repeat a prompt.
const RETRY: Duration = Duration::from_secs(60);

pub(crate) const PEER: &str = "peer";
pub(crate) const PEERING: &str = "peering";
pub(crate) const ENCRYPTION: &str = "encryption";
pub(crate) const SIGNING: &str = "signing";

type Key = Zeroizing<[u8; 32]>;

#[derive(Clone)]
struct Master {
    id: [u8; ID],
    key: Key,
}

#[derive(Debug)]
pub(crate) enum Trouble {
    Io(io::Error),
    /// The keystore answers but no longer holds the master key of this file.
    Lost,
    Unavailable(String),
    Damaged,
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Trouble::Io(e) => write!(f, "{e}"),
            Trouble::Lost => {
                write!(f, "This key is locked to another computer or user account. Import a backup of your keys.")
            }
            Trouble::Unavailable(e) => write!(f, "The system keystore is unavailable. {e}"),
            Trouble::Damaged => write!(f, "The key file is damaged. Import a backup of your keys."),
        }
    }
}

struct State {
    master: Option<Master>,
    failed: Option<(Instant, String)>,
    /// Whether new files are encrypted, or why they are not.
    sealing: Result<(), String>,
}

static STATE: Mutex<State> = Mutex::new(State { master: None, failed: None, sealing: Err(String::new()) });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Linux keystores block on D-Bus, which async threads must not do.
fn apart<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| s.spawn(run).join().expect("keystore thread"))
}

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(APP_ID, "master-key").map_err(err)
}

fn fetch() -> Result<Option<Master>, String> {
    let bytes = match entry()?.get_secret() {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(e) => return Err(err(e)),
    };
    if bytes.len() != ID + 32 {
        return Err("Its entry for Nova is damaged.".into());
    }
    let mut key = Zeroizing::new([0; 32]);
    key.copy_from_slice(&bytes[ID..]);
    Ok(Some(Master { id: bytes[..ID].try_into().unwrap(), key }))
}

fn generate() -> Master {
    let mut master = Master { id: [0; ID], key: Zeroizing::new([0; 32]) };
    OsRng.fill_bytes(&mut master.id);
    OsRng.fill_bytes(&mut *master.key);
    master
}

fn create() -> Result<Master, String> {
    let master = generate();
    entry()?.set_secret(&Zeroizing::new([&master.id[..], &master.key[..]].concat())).map_err(err)?;
    // Encrypt nothing until the keystore has returned the same key.
    match fetch()? {
        Some(kept) if kept.id == master.id && kept.key == master.key => Ok(master),
        _ => Err("It did not keep the key.".into()),
    }
}

/// Encrypt new key files from now on. `lock` guards creation across processes.
pub(crate) fn activate(lock: &Path) -> Result<(), String> {
    let mut state = state();
    let result = if std::env::var_os("NOVA_KEYSTORE").is_some_and(|v| v == "0") {
        Err("NOVA_KEYSTORE=0 turns it off.".into())
    } else {
        apart(|| {
            if let Some(master) = fetch()? {
                return Ok(master);
            }
            let _lock = crate::write_lock(lock)?;
            fetch()?.map_or_else(create, Ok)
        })
    };
    state.sealing = match result {
        Ok(master) => {
            (state.master, state.failed) = (Some(master), None);
            Ok(())
        }
        Err(e) => Err(e),
    };
    state.sealing.clone()
}

/// Use a random master key for this process only.
#[doc(hidden)]
pub fn activate_for_tests() {
    let mut state = state();
    (state.master, state.sealing) = (Some(generate()), Ok(()));
}

pub(crate) fn status() -> Result<(), String> {
    state().sealing.clone()
}

/// None means that the caller stores the key as it is.
pub(crate) fn seal(role: &str, secret: &[u8]) -> Option<Vec<u8>> {
    let state = state();
    let master = state.master.as_ref().filter(|_| state.sealing.is_ok())?;
    let mut nonce = [0; NONCE];
    OsRng.fill_bytes(&mut nonce);
    let sealed = XChaCha20Poly1305::new((&*master.key).into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: secret, aad: role.as_bytes() })
        .expect("a short message");
    Some([&MAGIC[..], &master.id, &nonce, &sealed].concat())
}

pub(crate) fn unseal(role: &str, sealed: &[u8]) -> Result<Key, Trouble> {
    if sealed.len() != HEAD + 32 + 16 || !sealed.starts_with(MAGIC) {
        return Err(Trouble::Damaged);
    }
    let mut state = state();
    if state.master.is_none() {
        if let Some((_, e)) = state.failed.as_ref().filter(|(at, _)| at.elapsed() < RETRY) {
            return Err(Trouble::Unavailable(e.clone()));
        }
        match apart(fetch) {
            Ok(found) => state.master = Some(found.ok_or(Trouble::Lost)?),
            Err(e) => {
                state.failed = Some((Instant::now(), e.clone()));
                return Err(Trouble::Unavailable(e));
            }
        }
    }
    let master = state.master.as_ref().unwrap();
    if sealed[MAGIC.len()..][..ID] != master.id {
        return Err(Trouble::Lost);
    }
    let nonce = XNonce::from_slice(&sealed[MAGIC.len() + ID..HEAD]);
    let plain = XChaCha20Poly1305::new((&*master.key).into())
        .decrypt(nonce, Payload { msg: &sealed[HEAD..], aad: role.as_bytes() })
        .map(Zeroizing::new)
        .map_err(|_| Trouble::Damaged)?;
    let mut key = Zeroizing::new([0; 32]);
    key.copy_from_slice(&plain);
    Ok(key)
}

/// Read a key file, encrypted or not.
pub(crate) fn read(path: &Path, role: &str) -> Result<Key, Trouble> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(256));
    File::open(path).and_then(|f| f.take(256).read_to_end(&mut bytes)).map_err(Trouble::Io)?;
    if bytes.len() == 32 {
        let mut key = Zeroizing::new([0; 32]);
        key.copy_from_slice(&bytes);
        return Ok(key);
    }
    unseal(role, &bytes)
}

pub(crate) fn write(path: &Path, role: &str, key: &[u8; 32]) -> Result<(), String> {
    let sealed = seal(role, key);
    replace(path, sealed.as_deref().unwrap_or(key), true)
}

/// Write a private file in one step.
pub(crate) fn replace(path: &Path, bytes: &[u8], overwrite: bool) -> Result<(), String> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(err)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
    tmp.write_all(bytes).map_err(err)?;
    tmp.as_file().sync_all().map_err(err)?;
    if overwrite {
        tmp.persist(path).map_err(err)?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| match e.error.kind() {
            io::ErrorKind::AlreadyExists => format!("{} already exists.", path.display()),
            _ => err(e),
        })?;
    }
    Ok(())
}

pub(crate) fn is_plain(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.len() == 32)
}

/// Encrypt a key file that an earlier version stored as it is. A failure leaves it for next time.
pub(crate) fn upgrade(path: &Path, role: &str) {
    if status().is_ok() && is_plain(path) {
        if let Ok(key) = read(path, role) {
            let _ = write(path, role, &key);
        }
    }
}

/// Provision a service credential separately from the profile backup.
pub fn create_service_key(path: &Path) -> Result<(), String> {
    replace(path, &*generate().key, false)
}

const BINDING: &str = "service-key.id";

pub(crate) fn check_profile(dir: &Path) -> Result<(), String> {
    if dir.join(BINDING).try_exists().map_err(err)? {
        return Err("This service profile requires --master-key-file or --remote".into());
    }
    Ok(())
}

/// One credential provider per process, just as for the desktop keystore.
/// Bind only an empty profile. Never rotate an existing identity on a wrong key.
pub(crate) fn service(dir: &Path, path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(err)?;
    let meta = file.metadata().map_err(err)?;
    if !meta.is_file() || meta.len() != 32 {
        return Err("Expected a 32-byte service key file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 {
            return Err("The service key must be private (chmod 600)".into());
        }
    }
    let mut key = Zeroizing::new([0; 32]);
    file.read_exact(&mut *key).map_err(err)?;
    let digest = blake3::hash(&*key);
    let id = digest.as_bytes()[..ID].try_into().unwrap();
    let mut state = state();
    if state.master.is_some() {
        return Err("A credential provider is already active".into());
    }
    let _lock = crate::write_lock(dir)?;
    let marker = dir.join(BINDING);
    if marker.try_exists().map_err(err)? {
        if fs::read(marker).map_err(err)? != digest.as_bytes() {
            return Err("Wrong service key for this profile".into());
        }
    } else {
        for entry in fs::read_dir(dir).map_err(err)? {
            if entry.map_err(err)?.file_name() != "catalog.lock" {
                return Err("Use a new empty profile for a service credential".into());
            }
        }
        replace(&marker, digest.as_bytes(), false)?;
    }
    state.master = Some(Master { id, key });
    state.sealing = Ok(());
    Ok(())
}
