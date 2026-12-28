//! Introduce only verified endpoints registered on the seed socket.
use super::*;
use rand::seq::IteratorRandom;

pub(crate) const SAMPLE: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct DiscoveryConfig {
    pub no_lan: bool,
    pub no_internet: bool,
    #[cfg(test)]
    pub(crate) test_network: Option<libp2p::Multiaddr>,
    #[cfg(test)]
    pub(crate) test_router: Option<SocketAddr>,
    pub seed_port: u16,
    pub bootstrap: Vec<SocketAddrV4>,
}
impl DiscoveryConfig {
    pub fn from_env() -> Result<Self, String> {
        let mut config = Self::default();
        if let Ok(list) = std::env::var("NOVA_BOOTSTRAP") {
            for addr in list.split(',').filter(|s| !s.is_empty()) {
                config.bootstrap.push(addr.trim().parse().map_err(|_| "Expected NOVA_BOOTSTRAP=IPv4:port,...")?);
            }
        }
        if let Ok(port) = std::env::var("NOVA_SEED_PORT") {
            config.seed_port = port.parse().map_err(|_| "Invalid NOVA_SEED_PORT")?;
        }
        config.no_lan = match std::env::var("NOVA_NO_LAN").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(std::env::VarError::NotPresent) => false,
            _ => return Err("Expected NOVA_NO_LAN=0 or 1".into()),
        };
        config.no_internet = match std::env::var("NOVA_INTERNET").as_deref() {
            Ok("0") => true,
            Ok("1") | Err(std::env::VarError::NotPresent) => false,
            _ => return Err("Expected NOVA_INTERNET=0 or 1".into()),
        };
        Ok(config)
    }

    pub(super) fn internet(&self) -> bool {
        !self.no_internet && self.seed_port == 0 && self.bootstrap.is_empty()
    }

    pub(super) fn validate(&self) -> std::io::Result<()> {
        if self.seed_port == PORT
            || self.bootstrap.len() > SAMPLE
            || self.bootstrap.iter().any(|a| !usable(*a))
            || (self.no_lan && self.no_internet && self.seed_port == 0 && self.bootstrap.is_empty())
        {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
                "Use up to eight unicast IPv4 seeds or a seed port outside UDP 47474. Disabling both LAN and internet discovery requires at least one."));
        }
        Ok(())
    }
}

fn usable(a: SocketAddrV4) -> bool {
    a.port() != 0 && a.port() != PORT && !a.ip().is_unspecified() && !a.ip().is_broadcast() && !a.ip().is_multicast()
}

/// Prevent remote seeds from redirecting probes to local services.
pub(super) fn may_introduce(seed: SocketAddr, contact: SocketAddr) -> bool {
    let (IpAddr::V4(seed), IpAddr::V4(contact)) = (seed.ip(), contact.ip()) else { return false };
    (!contact.is_loopback() || seed.is_loopback()) && (!contact.is_link_local() || seed.is_link_local())
}

#[derive(Clone, Copy)]
pub(super) enum Origin {
    Lan,
    Introduced,
    Registered { nonce: u64, at: Instant },
}

pub(super) struct Seeds {
    pub config: DiscoveryConfig,
    pub block_port: u16,
    pending: Mutex<HashMap<SocketAddr, (u64, Instant)>>,
}

impl Seeds {
    pub fn new(config: DiscoveryConfig, block_port: u16) -> Self {
        Self { config, block_port, pending: Mutex::default() }
    }

    pub fn announce(&self, socket: &UdpSocket, token: u64) {
        for &seed in &self.config.bootstrap {
            let nonce = rand::random::<u64>();
            self.pending.lock().unwrap().insert(seed.into(), (nonce, Instant::now()));
            let _ = socket.send_to(format!("{MAGIC} JOIN {token:016x} {} {nonce}", self.block_port).as_bytes(), seed);
        }
    }

    pub fn accept(&self, addr: SocketAddr, nonce: u64) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if pending.get(&addr).is_some_and(|(n, t)| *n == nonce && t.elapsed() < ANNOUNCE_INTERVAL) {
            pending.remove(&addr);
            return true;
        }
        false
    }

    /// Introduce verified peers. The target itself may be behind NAT, where nobody can check it.
    pub fn reply(&self, map: &HashMap<SocketAddr, Seen>, socket: &UdpSocket, target: SocketAddr, token: u64) {
        let Some(seen) = map.get(&target) else { return };
        let Origin::Registered { nonce, at } = seen.origin else { return };
        if at.elapsed() >= ANNOUNCE_INTERVAL {
            return;
        }
        let mut reply = format!("{MAGIC} PEERS {token:016x} {} {nonce}", self.block_port);
        let eligible = map.iter().filter(|(addr, s)| {
            **addr != target
                && s.at.elapsed() < PEER_TIMEOUT
                && matches!(s.origin,Origin::Registered{at,..} if at.elapsed()<PEER_TIMEOUT)
                && s.id().is_some()
                && s.id() != seen.id()
        });
        for (addr, s) in eligible.choose_multiple(&mut rand::thread_rng(), SAMPLE) {
            reply.push_str(&format!(" {addr}/{:016x}/{}", s.session, s.block_port));
        }
        let _ = socket.send_to(reply.as_bytes(), target);
    }
}

pub(super) fn contact(field: &str) -> Option<(SocketAddr, u64, u16)> {
    let (addr, rest) = field.split_once('/')?;
    let (session, port) = rest.split_once('/')?;
    let addr = addr.parse::<SocketAddrV4>().ok()?;
    let port = port.parse::<u16>().ok()?;
    if !is_session(session) || !usable(addr) || port == 0 {
        return None;
    }
    Some((addr.into(), u64::from_str_radix(session, 16).ok()?, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Nova;

    #[test]
    fn introductions_are_bounded_and_solicited() {
        let source = (Ipv4Addr::LOCALHOST, 30001).into();
        let seeds = Seeds::new(DiscoveryConfig::default(), 30002);
        seeds.pending.lock().unwrap().insert(source, (42, Instant::now()));
        assert!(!seeds.accept((Ipv4Addr::LOCALHOST, 30003).into(), 42));
        assert!(!seeds.accept(source, 43));
        assert!(seeds.accept(source, 42));
        assert!(!seeds.accept(source, 42));
        seeds.pending.lock().unwrap().insert(source, (42, Instant::now() - ANNOUNCE_INTERVAL));
        assert!(!seeds.accept(source, 42));
        let base = format!("{MAGIC} PEERS 1234567890abcdef 1234 42");
        for bad in ["127.0.0.1:0", "0.0.0.0:1234", "224.1.1.1:1234", "255.255.255.255:22"] {
            assert!(parse(format!("{base} {bad}/1234567890abcdef/80").as_bytes()).is_none());
        }
        let at = |ip: [u8; 4]| SocketAddr::from((ip, 30001));
        assert!(may_introduce(at([127, 0, 0, 1]), at([127, 0, 0, 1])));
        assert!(may_introduce(at([10, 0, 0, 1]), at([10, 0, 0, 2])));
        assert!(!may_introduce(at([10, 0, 0, 1]), at([127, 0, 0, 1])));
        assert!(!may_introduce(at([203, 0, 113, 1]), at([169, 254, 169, 254])));
        let peer = " 127.0.0.1:30001/1234567890abcdef/30002";
        assert!(parse(format!("{base}{}", peer.repeat(SAMPLE)).as_bytes()).is_some());
        assert!(parse(format!("{base}{}", peer.repeat(SAMPLE + 1)).as_bytes()).is_none());
    }

    fn wait_for(f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(8);
        while !f() {
            assert!(Instant::now() < until, "unicast discovery timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn seed_introduces_two_peers_without_lan_or_local_data() {
        let tmp = tempfile::tempdir().unwrap();
        let open = |name: &str| Nova::open(tmp.path().join(name)).unwrap();
        let mut seed = open("seed");
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(endpoint) = socket.local_addr().unwrap() else { unreachable!() };
        drop(socket);
        seed.connect_with(
            DiscoveryConfig { no_lan: true, seed_port: endpoint.port(), bootstrap: vec![], ..Default::default() },
            |_| {},
        )
        .unwrap();
        let config = DiscoveryConfig { no_lan: true, seed_port: 0, bootstrap: vec![endpoint], ..Default::default() };
        let mut owner = open("owner");
        owner.generate_key("key", None).unwrap();
        let db = owner.create_index("Archive").unwrap();
        let input = tmp.path().join("input");
        let bytes = vec![77; 1_100_000];
        std::fs::write(&input, &bytes).unwrap();
        owner.add_files(&db.id, &[input], &Default::default()).unwrap();
        let v = owner.publish(&db.id, "key", None).unwrap();
        owner.connect_with(config.clone(), |_| {}).unwrap();
        wait_for(|| seed.peers().len() == 1);
        let start = Instant::now();
        let mut reader = open("reader");
        reader.connect_with(config, |_| {}).unwrap();
        let target = owner.peer_id().unwrap();
        wait_for(|| reader.peers().iter().any(|p| p.id == target));
        let ms = start.elapsed().as_secs_f64() * 1000.;
        assert!(!reader.network.as_ref().unwrap().discovery.lan);
        assert!(!seed.files.has(&crate::parse_hash(&v.id).unwrap()));
        reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let hit = reader.file(&v.id, 1).unwrap();
        let paths = reader.download(&hit, &[], Some(&tmp.path().join("out")), |_| {}).unwrap();
        assert_eq!(std::fs::read(&paths[0]).unwrap(), bytes);
        owner.rename_index(&db.id, "Archive 2").unwrap();
        let updated = owner.publish(&db.id, "key", None).unwrap();
        wait_for(|| reader.followed().unwrap().iter().any(|k| k.version == updated.id));
        println!(
            "SCALE {}",
            serde_json::json!({"case":"bootstrap","peers":3,"lan":false,"subscriber_ms":ms,
            "download":bytes.len(),"updated":true,"seed_has_catalog":false})
        );
    }
}
