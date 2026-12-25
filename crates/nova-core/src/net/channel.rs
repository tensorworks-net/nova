//! Every connection is a Noise session with temporary keys. The two sides prove their IDs inside it, bound to the
//! session, so nobody between them can take part. A peering key is proved in a second session within the first,
//! which then replaces it.
use super::*;
use crate::access::Secret;
use snow::{Builder, TransportState};

const PUBLIC: &str = "Noise_NN_25519_ChaChaPoly_BLAKE2s";
const PRIVATE: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const HELLO: &[u8; 8] = b"NOVAID03";
const TAG: usize = 16;
const OPEN: usize = 32 + 1 + TAG;
const ANSWER: usize = 32 + TAG;
const MAX_FRAME: usize = 65535;

pub(super) struct Channel {
    stream: Wire,
    noise: TransportState,
    id: Hash,
    inbox: Vec<u8>,
}

fn refused(e: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("Encrypted session failed: {e}"))
}

pub(super) fn outsider() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "This peer does not hold the peering key")
}

impl Channel {
    fn new(stream: Wire, noise: snow::HandshakeState) -> io::Result<Self> {
        let id = noise.get_handshake_hash().try_into().expect("32 bytes");
        Ok(Self { stream, noise: noise.into_transport_mode().map_err(refused)?, id, inbox: vec![] })
    }

    pub fn open(mut stream: Wire, cancel: Option<&crate::DownloadCancel>) -> io::Result<Self> {
        let mut noise = noise(PUBLIC, HELLO, None).and_then(Builder::build_initiator).map_err(refused)?;
        let mut hello = [0; 8 + 32];
        hello[..8].copy_from_slice(HELLO);
        noise.write_message(&[], &mut hello[8..]).map_err(refused)?;
        write_frame(&mut stream, &hello, None)?;
        let mut answer = [0; ANSWER];
        read_frame_for(&mut stream, &mut answer, cancel)?;
        noise.read_message(&answer, &mut [0; ANSWER]).map_err(refused)?;
        Self::new(stream, noise)
    }

    pub fn accept(mut stream: Wire) -> io::Result<Self> {
        let mut hello = [0; 8 + 32];
        read_frame(&mut stream, &mut hello)?;
        if &hello[..8] != HELLO {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut noise = noise(PUBLIC, HELLO, None).and_then(Builder::build_responder).map_err(refused)?;
        noise.read_message(&hello[8..], &mut [0; 32]).map_err(refused)?;
        let mut answer = [0; ANSWER];
        noise.write_message(&[], &mut answer).map_err(refused)?;
        write_frame(&mut stream, &answer, None)?;
        Self::new(stream, noise)
    }

    /// Both sides have the same one, and it is different in every session.
    pub fn id(&self) -> Hash {
        self.id
    }

    #[cfg(test)]
    pub fn cut(&self) {
        let Wire::Tcp(stream) = &self.stream else { panic!() };
        stream.shutdown(std::net::Shutdown::Both).unwrap();
    }

    pub fn recv(&mut self, buf: &mut [u8], cancel: Option<&crate::DownloadCancel>) -> io::Result<()> {
        self.read(buf, cancel, IO_TIMEOUT, None)
    }

    /// Bytes that arrived but have not been read.
    pub fn waiting(&self) -> usize {
        self.inbox.len()
    }

    /// Read the body of a reply, which may be long and held back by a limit on either side.
    pub fn reply(&mut self, buf: &mut [u8], cancel: Option<&crate::DownloadCancel>, limit: Flow) -> io::Result<()> {
        let within = IO_TIMEOUT + Duration::from_secs(buf.len() as u64 / MIN_REPLY_RATE);
        self.read(buf, cancel, within, Some(limit))
    }

    /// One deadline covers all fragments of a message.
    fn read(
        &mut self,
        buf: &mut [u8],
        cancel: Option<&crate::DownloadCancel>,
        within: Duration,
        limit: Option<Flow>,
    ) -> io::Result<()> {
        let deadline = &mut (Instant::now() + within);
        while self.inbox.len() < buf.len() {
            let mut len = [0; 2];
            read_until(&mut self.stream, &mut len, cancel, deadline, limit)?;
            let mut frame = vec![0; usize::from(u16::from_be_bytes(len))];
            read_until(&mut self.stream, &mut frame, cancel, deadline, limit)?;
            let mut data = vec![0; frame.len()];
            let n = self.noise.read_message(&frame, &mut data).map_err(refused)?;
            if n == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.inbox.extend_from_slice(&data[..n]);
        }
        buf.copy_from_slice(&self.inbox[..buf.len()]);
        self.inbox.drain(..buf.len());
        Ok(())
    }

    pub fn send(&mut self, data: &[u8], limit: Option<Flow>) -> io::Result<()> {
        let mut out = Vec::with_capacity(data.len() + (data.len() / (MAX_FRAME - TAG) + 1) * (TAG + 2));
        for part in data.chunks(MAX_FRAME - TAG) {
            let at = out.len();
            out.extend_from_slice(&((part.len() + TAG) as u16).to_be_bytes());
            out.resize(at + 2 + part.len() + TAG, 0);
            self.noise.write_message(part, &mut out[at + 2..]).map_err(refused)?;
        }
        write_frame(&mut self.stream, &out, limit)
    }

    /// Prove that this side holds a peering key.
    pub fn join(mut self, key: &Secret, public: bool, cancel: Option<&crate::DownloadCancel>) -> io::Result<Self> {
        let mine = rand::random::<Hash>();
        self.send(&[mine.as_slice(), &PRIVATE_SESSION.to_be_bytes(), &[0; 8]].concat(), None)?;
        let mut theirs = [0; 32];
        self.recv(&mut theirs, cancel)?;
        let prologue = prologue(&self.id, &mine, &theirs);
        let mut noise = noise(PRIVATE, &prologue, Some(key)).and_then(Builder::build_initiator).map_err(refused)?;
        let mut open = [0; OPEN];
        noise.write_message(&[public as u8], &mut open).map_err(refused)?;
        self.send(&[hint(key, &prologue).as_bytes().as_slice(), &open].concat(), None)?;
        let mut answer = [0; ANSWER];
        self.recv(&mut answer, cancel).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => {
                outsider()
            }
            _ => e,
        })?;
        noise.read_message(&answer, &mut [0; ANSWER]).map_err(refused)?;
        Self::new(self.stream, noise)
    }

    pub fn admit(mut self, files: &FileStore, theirs: &Hash) -> Option<(Self, FileStore)> {
        // Reply before checking membership to avoid disclosing private stores.
        let mine = rand::random::<Hash>();
        self.send(&mine, None).ok()?;
        let mut opening = [0; 32 + OPEN];
        self.recv(&mut opening, None).ok()?;
        let (named, open) = opening.split_at(32);
        let named: Hash = named.try_into().unwrap();
        let prologue = prologue(&self.id, theirs, &mine);
        let realm = files
            .realms
            .as_ref()?
            .list()
            .into_iter()
            .find(|r| r.peering.as_ref().is_some_and(|key| hint(key, &prologue) == named))?;
        let key = realm.peering.clone()?;
        let mut noise = noise(PRIVATE, &prologue, Some(&key)).and_then(Builder::build_responder).ok()?;
        let mut scope = [0; OPEN];
        if noise.read_message(open, &mut scope).ok()? != 1 || scope[0] > 1 {
            return None;
        }
        let mut answer = [0; ANSWER];
        noise.write_message(&[], &mut answer).ok()?;
        self.send(&answer, None).ok()?;
        let channel = Self::new(self.stream, noise).ok()?;
        Some((channel, if scope[0] == 1 { files.clone() } else { realm }))
    }
}

fn prologue(session: &Hash, client: &Hash, server: &Hash) -> Vec<u8> {
    [b"nova private session v2".as_slice(), session, client, server].concat()
}

fn hint(key: &Secret, prologue: &[u8]) -> blake3::Hash {
    blake3::keyed_hash(key.derive("nova private session hint v2").bytes(), prologue)
}

fn noise<'a>(pattern: &str, prologue: &'a [u8], key: Option<&'a Secret>) -> Result<Builder<'a>, snow::Error> {
    let builder = Builder::new(pattern.parse()?).prologue(prologue)?;
    match key {
        Some(key) => builder.psk(0, key.bytes()),
        None => Ok(builder),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IndexKeys, Nova};

    fn pair() -> (Wire, Wire) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (Wire::Tcp(near), Wire::Tcp(listener.accept().unwrap().0))
    }

    /// A server with a private index, and the key of it.
    fn private(dir: &std::path::Path) -> (Nova, Secret, Server) {
        let node = Nova::open(dir).unwrap();
        let key = Secret::generate();
        node.create_private_index("Private", &IndexKeys { peering: Some(key.clone()), encryption: None }).unwrap();
        let server = node.serve_direct().unwrap();
        (node, key, server)
    }

    /// Pass on everything between a new listener and `to`, and keep a copy. `change` edits what the server sends.
    fn tap(to: u16, change: impl Fn(&mut [u8], usize) + Send + 'static) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (addr, seen) = (listener.local_addr().unwrap(), Arc::<Mutex<Vec<u8>>>::default());
        let copy = seen.clone();
        thread::spawn(move || {
            let mut reader = listener.accept().unwrap().0;
            let mut server = TcpStream::connect((Ipv4Addr::LOCALHOST, to)).unwrap();
            let (mut from, mut into, kept) = (reader.try_clone().unwrap(), server.try_clone().unwrap(), copy.clone());
            thread::spawn(move || {
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    kept.lock().unwrap().extend(&buf[..n]);
                    let _ = into.write_all(&buf[..n]);
                }
                let _ = into.shutdown(std::net::Shutdown::Both);
            });
            let (mut buf, mut at) = ([0; 4096], 0);
            while let Ok(n @ 1..) = server.read(&mut buf) {
                change(&mut buf[..n], at);
                at += n;
                copy.lock().unwrap().extend(&buf[..n]);
                let _ = reader.write_all(&buf[..n]);
            }
            let _ = reader.shutdown(std::net::Shutdown::Both);
        });
        (addr, seen)
    }

    #[test]
    fn nothing_on_the_wire_can_be_read_or_changed() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let mut data = [0; 20_000];
        blake3::Hasher::new().finalize_xof().fill(&mut data);
        data[..40].copy_from_slice(b"a line that must not be seen by others. ");
        let (root, _) = node.files.import_bytes(&data).unwrap();
        let server = node.serve_direct().unwrap();
        let other = tempfile::tempdir().unwrap();
        let reader = Nova::open(other.path()).unwrap();
        let fetch = |addr: SocketAddr| {
            let mut fetcher = Fetcher::new(reader.files.clone(), vec![addr.into()]);
            fetcher.request(addr.into(), &root, 0, 0).ok().flatten()
        };
        let (addr, seen) = tap(server.port, |_, _| ());
        assert!(fetch(addr).is_some_and(|reply| reply.windows(40).any(|w| w == &data[..40])));
        let seen = seen.lock().unwrap();
        let holds = |part: &[u8]| seen.windows(part.len()).any(|w| w == part);
        assert!(seen.len() > data.len());
        assert!(!holds(&data[..16]) && !holds(&root), "neither the contents nor what was asked for");
        let id = server.identity.proof(Role::Server, &[0; 32]);
        assert!(!holds(&id[8..40]), "nor who serves it");

        for position in [0, 40, 60, 400] {
            let (addr, _) = tap(server.port, move |buf, at| {
                if (at..at + buf.len()).contains(&position) {
                    buf[position - at] ^= 1;
                }
            });
            assert!(fetch(addr).is_none(), "a change at {position} goes unnoticed");
        }
    }

    #[test]
    fn a_proof_cannot_be_passed_on_to_another_session() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let server = node.serve_direct().unwrap();
        // Someone in the middle has a session with each side and passes the server's proof on.
        let (near, far) = pair();
        let port = server.port;
        let middle = thread::spawn(move || {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let mut inner = Channel::open(Wire::Tcp(stream), None).unwrap();
            let mut proof = [0; PROOF];
            inner.recv(&mut proof, None).unwrap();
            let mut outer = Channel::accept(far).unwrap();
            outer.send(&proof, None).unwrap();
            (inner.id(), outer.id(), proof)
        });
        let mut channel = Channel::open(near, None).unwrap();
        let mut proof = [0; PROOF];
        channel.recv(&mut proof, None).unwrap();
        let (inner, outer, passed) = middle.join().unwrap();
        assert_eq!((channel.id(), proof), (outer, passed));
        assert!(identity::verify(Role::Server, &inner, &proof).is_ok());
        assert!(identity::verify(Role::Server, &outer, &proof).is_err());
    }

    #[test]
    fn readers_must_prove_who_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let (root, _) = node.files.import_bytes(b"test").unwrap();
        let server = node.serve_direct().unwrap();
        for genuine in [true, false] {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
            let mut channel = Channel::open(Wire::Tcp(stream), None).unwrap();
            channel.recv(&mut [0; PROOF], None).unwrap();
            let session = if genuine { channel.id() } else { [0; 32] };
            channel.send(&identity::passing(&session), None).unwrap();
            let _ = channel.send(&[root.as_slice(), &[0; 16]].concat(), None);
            assert_eq!(channel.recv(&mut [0; 4], None).is_ok(), genuine);
        }
    }

    #[test]
    fn a_recorded_opening_cannot_be_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let (_node, key, server) = private(dir.path());
        let mine = [2; 32];
        let start = || {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
            let mut channel = Channel::open(Wire::Tcp(stream), None).unwrap();
            channel.recv(&mut [0; PROOF], None).unwrap();
            let session = channel.id();
            channel.send(&identity::passing(&session), None).unwrap();
            channel.send(&[mine.as_slice(), &PRIVATE_SESSION.to_be_bytes(), &[0; 8]].concat(), None).unwrap();
            let mut theirs = [0; 32];
            channel.recv(&mut theirs, None).unwrap();
            (channel, prologue(&session, &mine, &theirs))
        };
        let opening = |key: &Secret, prologue: &[u8]| {
            let mut state = noise(PRIVATE, prologue, Some(key)).unwrap().build_initiator().unwrap();
            let mut open = [0; OPEN];
            state.write_message(&[0], &mut open).unwrap();
            [hint(key, prologue).as_bytes().as_slice(), &open].concat()
        };
        let accepted = |mut channel: Channel, opening: &[u8]| {
            channel.send(opening, None).unwrap();
            channel.recv(&mut [0; ANSWER], None).is_ok()
        };

        let (channel, prologue) = start();
        let recorded = opening(&key, &prologue);
        assert!(accepted(channel, &recorded));
        let (channel, prologue) = start();
        assert_ne!(hint(&key, &prologue).as_bytes(), &recorded[..32], "sessions cannot be linked");
        assert!(!accepted(channel, &recorded));
        let (channel, prologue) = start();
        assert!(!accepted(channel, &opening(&Secret::generate(), &prologue)));
        let (channel, prologue) = start();
        let mut forged = opening(&Secret::generate(), &prologue);
        forged[..32].copy_from_slice(hint(&key, &prologue).as_bytes());
        assert!(!accepted(channel, &forged));
    }

    #[test]
    fn members_join_with_the_key_and_others_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let (node, key, server) = private(dir.path());
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
        let joined = |key: &Secret| {
            let found = greet(&node.files_for_tests(), addr.into(), None).unwrap();
            assert_eq!(found.id, server.identity.id());
            found.channel.join(key, false, None).map(|_| ()).map_err(|e| e.kind())
        };
        assert_eq!(joined(&key), Ok(()));
        assert_eq!(joined(&Secret::generate()), Err(io::ErrorKind::PermissionDenied));
    }
}
