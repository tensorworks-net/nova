use super::*;
use crate::files::{FileStore, Hash, RANGE_BYTES};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305,
};
use std::collections::VecDeque;

const KEY: &str = "nova lan object lookup v1";
const WHOLE: u64 = u64::MAX;
/// Sample bits and milliseconds to listen for each question.
pub(crate) const ROUNDS: [(u8, u64); 3] = [(12, 12), (6, 12), (0, 56)];
/// Offers followed up per lookup.
pub(crate) const MAX_OFFERS: usize = 8;

#[derive(Default)]
pub(super) struct Rate(VecDeque<Instant>);
impl Rate {
    fn allow(&mut self, max: usize) -> bool {
        while self.0.front().is_some_and(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.0.pop_front();
        }
        if self.0.len() >= max {
            return false;
        }
        self.0.push_back(Instant::now());
        true
    }
}

pub(super) struct Question {
    topic: Hash,
    nonce: [u8; 24],
    ciphertext: [u8; 57],
}

impl Question {
    fn new(version: &Hash, root: &Hash, start: Option<u64>, bits: u8) -> Option<Self> {
        let nonce = rand::random::<[u8; 24]>();
        let mut data = [0; 41];
        data[40] = bits;
        data[..32].copy_from_slice(root);
        data[32..40].copy_from_slice(&start.unwrap_or(WHOLE).to_be_bytes());
        let cipher = XChaCha20Poly1305::new((&blake3::derive_key(KEY, version)).into());
        Some(Self {
            topic: blake3::derive_key(crate::protocol::PARTITIONS, version),
            nonce,
            ciphertext: cipher.encrypt((&nonce).into(), data.as_slice()).ok()?.try_into().ok()?,
        })
    }

    pub(super) fn parse(topic: &str, nonce: &str, data: &str) -> Option<Self> {
        let mut q = Self { topic: [0; 32], nonce: [0; 24], ciphertext: [0; 57] };
        hex::decode_to_slice(topic, &mut q.topic).ok()?;
        hex::decode_to_slice(nonce, &mut q.nonce).ok()?;
        hex::decode_to_slice(data, &mut q.ciphertext).ok()?;
        Some(q)
    }

    fn open(&self, version: &Hash) -> Option<(Hash, u64)> {
        let cipher = XChaCha20Poly1305::new((&blake3::derive_key(KEY, version)).into());
        let data = cipher.decrypt((&self.nonce).into(), self.ciphertext.as_slice()).ok()?;
        let bits = data[40];
        if !matches!(bits, 0 | 6 | 12) || rand::random::<u16>().trailing_zeros() < u32::from(bits) {
            return None;
        }
        let start = u64::from_be_bytes(data[32..40].try_into().ok()?);
        if start != WHOLE && (!start.is_multiple_of(RANGE_BYTES) || start >= crate::protocol::MAX_FILE_SIZE) {
            return None;
        }
        Some((data[..32].try_into().ok()?, start))
    }
}

fn holds(files: &FileStore, dataset: &Hash, root: &Hash, start: u64) -> bool {
    let replicas = crate::replication::dataset_dirs(files.base(), dataset);
    if start == WHOLE {
        return files.has(root) || replicas.iter().any(|dir| dir.join(hex::encode(root)).is_file());
    }
    files.size(root).ok().flatten().is_some_and(|n| n > start)
        || replicas.iter().any(|dir| dir.join(format!("r{}", crate::protocol::range_key(root, start))).is_file())
}

// Invalid or replayed questions must not consume the response quota.
#[derive(Default)]
struct Admission {
    rate: Rate,
    recent: VecDeque<[u8; 24]>,
}
impl Admission {
    fn open(&mut self, q: &Question, version: &Hash) -> Option<(Hash, u64)> {
        if self.recent.contains(&q.nonce) {
            return None;
        }
        let wanted = q.open(version)?;
        if !self.rate.allow(64) {
            return None;
        }
        if self.recent.len() >= 1024 {
            self.recent.pop_front();
        }
        self.recent.push_back(q.nonce);
        Some(wanted)
    }
}

// Bind each offer to the challenge and responding endpoint.
fn offer(version: &Hash, nonce: &[u8; 24], session: u64, port: u16) -> String {
    let mut h = blake3::Hasher::new_keyed(version);
    h.update(b"nova offer v1");
    h.update(nonce);
    h.update(&session.to_be_bytes());
    h.update(&port.to_be_bytes());
    h.finalize().to_hex().to_string()
}

pub(super) struct Responder {
    files: FileStore,
    jobs: mpsc::SyncSender<Job>,
}

struct Job {
    from: SocketAddr,
    question: Question,
    files: FileStore,
    alias: Hash,
    dataset: Hash,
}
impl Responder {
    pub(super) fn start(server: &Server, socket: UdpSocket) -> std::io::Result<Self> {
        let identity = server.identity.clone();
        let port = server.port;
        let (jobs, rx) = mpsc::sync_channel::<Job>(16);
        spawn("nova-find", move || {
            let mut admission = Admission::default();
            while let Ok(Job { from, question: q, files, alias, dataset }) = rx.recv() {
                if files.peering.is_none() && crate::access::private_only(files.base()) {
                    continue;
                }
                if admission.open(&q, &alias).is_some_and(|(root, start)| holds(&files, &dataset, &root, start)) {
                    let token = identity.token();
                    let packet = format!("{MAGIC} HERE {token:016x} {port} {}", offer(&alias, &q.nonce, token, port));
                    let _ = socket.send_to(packet.as_bytes(), from);
                }
            }
        })?;
        Ok(Self { files: server.files.clone(), jobs })
    }

    pub(super) fn request(&self, addr: SocketAddr, q: Question) {
        let realms = self.files.realms.iter().flat_map(|r| r.snapshot());
        for files in std::iter::once(self.files.clone()).chain(realms) {
            let known = files.heads.snapshot();
            if let Some(v) = known.versions.get(&q.topic) {
                let (alias, dataset) = (v.alias, v.dataset);
                let _ = self.jobs.try_send(Job { from: addr, question: q, files, alias, dataset });
                return;
            }
        }
    }
}

impl Discovery {
    // Isolate concurrent lookups from discovery traffic.
    pub(crate) fn find(
        &self,
        files: &FileStore,
        version: &Hash,
        root: &Hash,
        start: Option<u64>,
        tried: &[Endpoint],
    ) -> Option<Endpoint> {
        let version = &files.alias(version);
        if files.peering.is_none() && crate::access::private_only(files.base()) {
            return None;
        }
        if !self.lan
            || self.lifetime.lock().unwrap().is_none()
            || !crate::connection::load(&self.profile).is_ok_and(|r| !r.restricted())
            || !self.find_rate.lock().unwrap().allow(16)
        {
            return None;
        }
        let socket = open_unicast(0, true).ok()?;
        let interfaces = super::lan::interfaces();
        let own = self.identity.token();
        let mut pending = HashMap::new();
        let mut challenges = vec![];
        let mut failed: Vec<IpAddr> = vec![];
        let started = Instant::now();
        let mut buf = [0; 512];
        for (bits, ms) in ROUNDS {
            let q = Question::new(version, root, start, bits)?;
            challenges.push(q.nonce);
            let msg = format!(
                "{MAGIC} FIND {own:016x} {} {} {}",
                hex::encode(q.topic),
                hex::encode(q.nonce),
                hex::encode(q.ciphertext)
            );
            if !super::lan::multicast(&socket, &interfaces, msg.as_bytes()) {
                return None;
            }
            let until = Instant::now() + Duration::from_millis(ms);
            while let Some(wait) = until.checked_duration_since(Instant::now()) {
                socket.set_read_timeout(Some(wait)).ok()?;
                let Ok((n, addr)) = socket.recv_from(&mut buf) else { break };
                match parse(&buf[..n]) {
                    Some(Message::Here { id, block_port, tag })
                        if id != own
                            && pending.len() < MAX_OFFERS
                            && !failed.contains(&addr.ip())
                            && challenges.iter().any(|nonce| offer(version, nonce, id, block_port) == tag) =>
                    {
                        let target = SocketAddr::new(addr.ip(), block_port);
                        if tried.iter().any(|p| p.addr == target) || pending.contains_key(&addr) {
                            continue;
                        }
                        let challenge = rand::random::<u64>();
                        pending.insert(addr, (id, target, challenge));
                        let _ = socket.send_to(format!("{MAGIC} PING {own:016x} {challenge}").as_bytes(), addr);
                    }
                    Some(Message::Pong { id, seq, .. }) => {
                        let Some(&(session, target, challenge)) = pending.get(&addr) else { continue };
                        if id != session || seq != challenge {
                            continue;
                        }
                        if failed.contains(&addr.ip()) {
                            continue;
                        }
                        let Some(key) = net::identify(files, target, session) else {
                            failed.push(addr.ip());
                            if started.elapsed() > Duration::from_secs(6) {
                                return None;
                            }
                            continue;
                        };
                        if key != self.identity.id() {
                            let mut map = self.peers.lock().unwrap();
                            if map.len() >= super::CAP && !map.contains_key(&addr) {
                                let victim = *map.iter().min_by_key(|(_, s)| (s.id().is_some(), s.at))?.0;
                                map.remove(&victim);
                            }
                            let mut seen = Seen::new(Origin::Lan, session, target.port());
                            seen.verified = Some((key, seen.at));
                            map.insert(addr, seen);
                            return Some(Endpoint { internet: false, addr: target, id: Some(key) });
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{files::hash_bytes, net::Fetcher, replication::Policy, Nova};

    #[test]
    fn lookup_is_scoped_and_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileStore::open(&tmp.path().join("files")).unwrap();
        let root = hash_bytes(b"hello");
        store.import_bytes(b"hello").unwrap();
        let mut q = Question::new(&[1; 32], &root, None, 0).unwrap();
        let (wanted, start) = q.open(&[1; 32]).unwrap();
        assert_eq!((wanted, start), (root, WHOLE));
        assert!(holds(&store, &[0; 32], &wanted, start));
        assert!(!holds(&store, &[0; 32], &[5; 32], start));
        let mut admission = Admission::default();
        let mut forged = Question::new(&[1; 32], &root, None, 0).unwrap();
        forged.ciphertext[0] ^= 1;
        for _ in 0..200 {
            assert!(admission.open(&forged, &[1; 32]).is_none());
        }
        assert!(admission.open(&q, &[1; 32]).is_some());
        for _ in 0..200 {
            assert!(admission.open(&q, &[1; 32]).is_none());
        }
        let next = Question::new(&[1; 32], &root, None, 0).unwrap();
        assert!(admission.open(&next, &[1; 32]).is_some());
        assert_ne!(offer(&[1; 32], &q.nonce, 42, 123), offer(&[1; 32], &q.nonce, 42, 124));
        assert_eq!(q.open(&[2; 32]), None);
        q.ciphertext[0] ^= 1;
        assert_eq!(q.open(&[1; 32]), None);
        assert!(Question::parse("..", "xx", "!").is_none());
        let mut rate = Rate::default();
        assert!(rate.allow(1) && !rate.allow(1));
    }

    #[test]
    #[ignore = "requires an isolated multicast network namespace and 8192 descriptors"]
    fn outside_table() {
        assert_eq!(std::env::var("NOVA_ISOLATED_TEST").as_deref(), Ok("1"));
        let tmp = tempfile::tempdir().unwrap();
        let node = |name: &str| Nova::open(tmp.path().join(name)).unwrap();
        let publisher = node("pub");
        publisher.generate_key("demo", None).unwrap();
        let db = publisher.create_index("Discovery").unwrap();
        let input = tmp.path().join("input");
        let mut bytes = vec![77; 2 * RANGE_BYTES as usize];
        bytes[RANGE_BYTES as usize..].fill(189);
        std::fs::write(&input, &bytes).unwrap();
        publisher.add_files(&db.id, &[input], &Default::default()).unwrap();
        let root = hash_bytes(&bytes);
        let pub_server = publisher.serve_direct().unwrap();
        let v = publisher.publish(&db.id, "demo", None).unwrap();
        let version = crate::parse_hash(&v.id).unwrap();
        let mut holder = node("holder");
        let mut other_half = node("other-half");
        let mut reader = node("reader");
        for (n, offset) in [(&mut holder, 0), (&mut other_half, RANGE_BYTES)] {
            n.set_peers(vec![(Ipv4Addr::LOCALHOST, pub_server.port).into()]);
            n.fetch_light(&v.id, Some(&v.signer)).unwrap();
            let metadata = offset != 0;
            let mut prefixes = vec![crate::protocol::range_key(&root, offset)[..32].into()];
            if metadata {
                prefixes.push(crate::protocol::file_key(1)[..32].into());
            }
            let status = n.replicate(&v.id, Policy { metadata, prefixes, ..Default::default() }).unwrap();
            assert_eq!((status.chunks_held, status.metadata_held), (1, u64::from(metadata)));
            n.set_peers(vec![]);
        }
        drop(pub_server);
        drop(publisher);
        const LIVE: usize = 256;
        let other: Vec<_> = (0..LIVE).map(|i| node(&i.to_string()).serve_direct().unwrap()).collect();
        reader.connect(|_| {}).unwrap();
        let lan = &reader.network.as_ref().unwrap().discovery;
        let fill = || {
            let mut map = lan.peers.lock().unwrap();
            map.clear();
            let now = Instant::now();
            for i in 0..CAP {
                let s = &other[i % LIVE];
                let addr = (Ipv4Addr::LOCALHOST, (i + 1) as u16).into();
                map.insert(
                    addr,
                    Seen {
                        verified: (i < LIVE).then(|| (s.identity.id(), now)),
                        ..Seen::new(Origin::Lan, s.identity.token(), s.port)
                    },
                );
            }
        };
        fill();
        holder.connect(|_| {}).unwrap();
        let owner = holder.network.as_ref().unwrap().discovery.identity.id();
        for (label, n, routed) in [("blind", LIVE, false), ("find", LIVE, true), ("empty", 0, true)] {
            fill();
            let mut peers = lan.block_addrs();
            assert_eq!(peers.len(), LIVE);
            assert!(!peers.iter().any(|p| p.id == Some(owner)));
            peers.truncate(n);
            let mut f = Fetcher::planned(reader.files.clone(), peers);
            if routed {
                f = f.routed(version);
            }
            use std::sync::atomic::Ordering::Relaxed;
            crate::scale::OBJECT.store(0, Relaxed);
            let now = Instant::now();
            let chunk = f.chunk(&root, bytes.len() as u64, 0);
            let attempts = crate::scale::OBJECT.load(Relaxed);
            println!(
                "SCALE {}",
                serde_json::json!({"case":"outside_table","mode":label,"peers":n,
                "ms":now.elapsed().as_secs_f64()*1000.0,"received":chunk.is_ok(),"requests":attempts})
            );
            if routed {
                assert_eq!(chunk.unwrap().1, bytes[..RANGE_BYTES as usize]);
                assert_eq!(attempts, n.min(2) as u64 + 1);
                let now = lan.block_addrs();
                assert_eq!(now.len(), LIVE + 1);
                assert_eq!(lan.peers.lock().unwrap().len(), CAP);
                assert!(now.iter().any(|p| p.id == Some(owner)));
            } else {
                assert!(chunk.is_err());
                assert_eq!(attempts, LIVE as u64);
            }
        }
        assert!(lan.find(&reader.files, &version, &root, Some(RANGE_BYTES), &[]).is_none());
        assert!(lan.find(&reader.files, &[0; 32], &root, Some(0), &[]).is_none());

        use std::sync::atomic::Ordering::Relaxed;
        other_half.connect(|_| {}).unwrap();
        fill();
        crate::scale::OBJECT.store(0, Relaxed);
        let now = Instant::now();
        reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let setup = crate::scale::OBJECT.swap(0, Relaxed);
        fill();
        let local = reader.search(Some(&v.id), "id=1", 1, 0).unwrap();
        assert!(!local.complete && local.hits.is_empty());
        assert_eq!(crate::scale::OBJECT.load(Relaxed), 0);
        let hit = reader.file(&v.id, 1).unwrap();
        let metadata = crate::scale::OBJECT.swap(0, Relaxed);
        fill();
        let paths = reader.download(&hit, &[], Some(&tmp.path().join("out")), |_| {}).unwrap();
        assert_eq!(std::fs::read(&paths[0]).unwrap(), bytes);
        let requests = crate::scale::OBJECT.load(Relaxed);
        println!(
            "SCALE {}",
            serde_json::json!({"case":"split_download","peers":LIVE,"table":CAP,
          "bytes":bytes.len(),"setup":setup,"metadata":metadata,"range_requests":requests,
          "ms":now.elapsed().as_secs_f64()*1000.0,"publisher":false})
        );
        assert_eq!((setup, metadata, requests), (5, 5, 6));
    }
}
