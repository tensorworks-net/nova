//! Peer identity and publisher signing keys are independent.
use crate::{
    extensions,
    keystore::{self, Trouble},
    protocol::err,
    write_lock, Nova,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use serde::Serialize;
use std::{
    fs::{File, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use zeroize::Zeroizing;

const KEY: &str = "peer.key";
pub(crate) type Id = [u8; 32];

#[derive(Serialize, Debug, Clone)]
pub struct PeerIdentity {
    pub peer_id: String,
    pub new_id_on_start: bool,
}

fn fingerprint(public: &VerifyingKey) -> Id {
    *blake3::hash(public.as_bytes()).as_bytes()
}

fn load(dir: &Path) -> Result<Zeroizing<[u8; 32]>, Trouble> {
    keystore::read(&dir.join(KEY), keystore::PEER)
}

pub(crate) fn check_service_identity(dir: &Path) -> Result<(), String> {
    match load(dir) {
        Ok(_) => Ok(()),
        Err(Trouble::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot read service identity. {e}")),
    }
}

fn key(dir: &Path, replace: bool) -> Result<SigningKey, String> {
    if !replace {
        match load(dir) {
            Ok(seed) => return Ok(SigningKey::from_bytes(&seed)),
            Err(Trouble::Io(e)) if e.kind() == io::ErrorKind::NotFound => (),
            // A profile copied to another computer gets its own identity.
            Err(Trouble::Lost) => (),
            Err(e) => return Err(format!("Cannot read Nova peer key. {e}")),
        }
    }
    let signing = SigningKey::generate(&mut OsRng);
    keystore::write(&dir.join(KEY), keystore::PEER, signing.as_bytes())?;
    Ok(signing)
}

/// Encrypt a key that an earlier version stored as it is.
pub(crate) fn upgrade(dir: &Path) {
    keystore::upgrade(&dir.join(KEY), keystore::PEER);
}

struct Session {
    key: SigningKey,
    token: u64,
    /// All ticket keys derive from it, so none has to be kept.
    secret: [u8; 32],
}

impl Session {
    fn new(key: SigningKey) -> Self {
        Self { key, token: rand::random(), secret: rand::random() }
    }

    fn ticket(&self, name: TicketName) -> Ticket {
        let key = blake3::keyed_hash(&self.secret, &[b"nova ping ticket v3".as_slice(), &name].concat());
        Ticket { name, key: *key.as_bytes() }
    }
}

pub(crate) type TicketName = [u8; 16];
pub(crate) type Seal = [u8; 16];

/// A peer whose identity was checked hands one over in the same encrypted session. Its later PONGs then prove that
/// they come from the same peer.
#[derive(Clone)]
pub(crate) struct Ticket {
    pub name: TicketName,
    key: [u8; 32],
}

impl Ticket {
    pub const LEN: usize = 48;

    pub fn encode(&self) -> Vec<u8> {
        [self.name.as_slice(), &self.key].concat()
    }

    pub fn decode(bytes: &[u8; Self::LEN]) -> Self {
        Self { name: bytes[..16].try_into().unwrap(), key: bytes[16..].try_into().unwrap() }
    }

    /// The proof in a PONG with this token and challenge.
    pub fn seal(&self, token: u64, challenge: u64) -> Seal {
        let message = [token.to_be_bytes(), challenge.to_be_bytes()].concat();
        blake3::keyed_hash(&self.key, &message).as_bytes()[..16].try_into().unwrap()
    }
}

pub(crate) struct Identity {
    dir: PathBuf,
    session: Mutex<Session>,
}

impl Identity {
    // Only the first network lease can rotate the profile key.
    pub fn start(dir: &Path) -> Result<(Arc<Self>, File), String> {
        let _lock = write_lock(dir)?;
        let path = dir.join("peer.lock");
        let open = || File::options().read(true).write(true).create(true).truncate(false).open(&path).map_err(err);
        // Drop the probe before taking the shared lease. Explicit unlock can
        // report a lock violation on Wine. The catalog lock serializes starts.
        let first = match open()?.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(e)) => return Err(err(e)),
        };
        let lease = open()?;
        lease.lock_shared().map_err(err)?;
        let signing = key(dir, first && extensions::load(dir)?.new_peer_id_on_start)?;
        let session = Mutex::new(Session::new(signing));
        Ok((Arc::new(Self { dir: dir.to_owned(), session }), lease))
    }

    fn update(&self, key: SigningKey) {
        let mut session = self.session.lock().unwrap();
        if session.key.verifying_key() != key.verifying_key() {
            *session = Session::new(key);
        }
    }

    pub fn refresh(&self) {
        let mut session = self.session.lock().unwrap();
        if let Ok(seed) = load(&self.dir) {
            if session.key.as_bytes() != &*seed {
                *session = Session::new(SigningKey::from_bytes(&seed));
            }
        }
    }

    pub(crate) fn transport_key(&self) -> libp2p::identity::Keypair {
        libp2p::identity::Keypair::ed25519_from_bytes(self.session.lock().unwrap().key.to_bytes())
            .expect("valid Ed25519 key")
    }

    pub fn id(&self) -> Id {
        fingerprint(&self.session.lock().unwrap().key.verifying_key())
    }

    pub fn token(&self) -> u64 {
        self.session.lock().unwrap().token
    }

    pub fn issue_ticket(&self) -> Ticket {
        self.session.lock().unwrap().ticket(rand::random())
    }

    /// Answer a ping that names one of this session's tickets.
    pub fn seal(&self, ticket: TicketName, challenge: u64) -> Seal {
        let session = self.session.lock().unwrap();
        session.ticket(ticket).seal(session.token, challenge)
    }

    pub fn proof(&self, role: Role, session: &[u8]) -> [u8; PROOF] {
        let current = self.session.lock().unwrap();
        prove(&current.key, current.token, role, session)
    }
}

/// The side of a connection that proves its ID. A proof of one side is not valid for the other.
#[derive(Clone, Copy)]
pub(crate) enum Role {
    Reader,
    Server,
}

pub(crate) const PROOF: usize = 8 + 32 + 64;

fn message(role: Role, session: &[u8], header: &[u8]) -> Vec<u8> {
    let context = match role {
        Role::Reader => b"nova reader v2",
        Role::Server => b"nova server v2",
    };
    [context, session, header].concat()
}

/// The token, the public key and a signature that is only valid for this session.
fn prove(key: &SigningKey, token: u64, role: Role, session: &[u8]) -> [u8; PROOF] {
    let mut proof = [0; PROOF];
    proof[..8].copy_from_slice(&token.to_be_bytes());
    proof[8..40].copy_from_slice(key.verifying_key().as_bytes());
    let signature = key.sign(&message(role, session, &proof[..40]));
    proof[40..].copy_from_slice(&signature.to_bytes());
    proof
}

/// The proof of a reader that is not on the network and has no peer ID.
pub(crate) fn passing(session: &[u8]) -> [u8; PROOF] {
    prove(&SigningKey::generate(&mut OsRng), 0, Role::Reader, session)
}

pub(crate) fn verify(role: Role, session: &[u8], proof: &[u8; PROOF]) -> io::Result<(u64, Id)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid Nova peer signature");
    let public = VerifyingKey::from_bytes(proof[8..40].try_into().unwrap()).map_err(|_| invalid())?;
    let signature = Signature::from_bytes(proof[40..].try_into().unwrap());
    public.verify_strict(&message(role, session, &proof[..40]), &signature).map_err(|_| invalid())?;
    Ok((u64::from_be_bytes(proof[..8].try_into().unwrap()), fingerprint(&public)))
}

impl Nova {
    pub fn peer_identity(&self) -> Result<PeerIdentity, String> {
        self.change_identity(None, false)
    }

    pub fn set_new_peer_id_on_start(&self, enabled: bool) -> Result<PeerIdentity, String> {
        self.change_identity(Some(enabled), false)
    }

    pub fn regenerate_peer_id(&self) -> Result<PeerIdentity, String> {
        self.change_identity(None, true)
    }

    fn change_identity(&self, setting: Option<bool>, replace: bool) -> Result<PeerIdentity, String> {
        let _lock = write_lock(&self.profile)?;
        let mut settings = extensions::load(&self.profile)?;
        let signing = key(&self.profile, replace)?;
        if let Some(enabled) = setting {
            settings.new_peer_id_on_start = enabled;
            extensions::save(&self.profile, &settings)?;
        }
        let peer_id = hex::encode(fingerprint(&signing.verifying_key()));
        if let Some(n) = &self.network {
            n.discovery.identity.update(signing);
            if replace {
                n.discovery.announce_now();
            }
        }
        Ok(PeerIdentity { peer_id, new_id_on_start: settings.new_peer_id_on_start })
    }
}

pub(crate) fn profile_id(dir: &Path) -> Result<Id, String> {
    let _lock = write_lock(dir)?;
    Ok(fingerprint(&key(dir, false)?.verifying_key()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proof_is_bound_to_its_session_side_token_and_key() {
        let d = tempfile::tempdir().unwrap();
        let (identity, _lease) = Identity::start(d.path()).unwrap();
        let session = [0x55; 32];
        let proof = identity.proof(Role::Server, &session);
        assert_eq!(verify(Role::Server, &session, &proof).unwrap(), (identity.token(), identity.id()));
        assert!(verify(Role::Server, &[0x56; 32], &proof).is_err());
        assert!(verify(Role::Reader, &session, &proof).is_err());
        for index in [0, 8, 40, 103] {
            let mut damaged = proof;
            damaged[index] ^= 0x80;
            assert!(verify(Role::Server, &session, &damaged).is_err());
        }
        assert_ne!(
            verify(Role::Reader, &session, &passing(&session)).unwrap(),
            verify(Role::Reader, &session, &passing(&session)).unwrap()
        );
    }
}
