use super::*;
use crate::Nova;
use futures::StreamExt;
use libp2p::{
    identify, kad,
    multiaddr::Protocol,
    noise, relay,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux, SwarmBuilder,
};

#[derive(NetworkBehaviour)]
#[behaviour(prelude = "libp2p::swarm::derive_prelude")]
struct Hub {
    identify: identify::Behaviour,
    kad: kad::Behaviour<kad::store::MemoryStore>,
    relay: relay::Behaviour,
    streams: libp2p_stream::Behaviour,
}

// The only DHT server and circuit relay in these tests is a loopback fixture.
// Clients publish only the circuit address, so the first dial must use it.
async fn hub() -> (DiscoveryConfig, Arc<Mutex<HashSet<RecordKey>>>, libp2p_stream::Control) {
    let mut server = SwarmBuilder::with_new_identity()
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)
        .unwrap()
        .with_quic()
        .with_behaviour(|key| {
            let id = key.public().to_peer_id();
            let mut config = kad::Config::new(kad::PROTOCOL_NAME);
            config.set_record_filtering(kad::StoreInserts::FilterBoth);
            let mut kad = kad::Behaviour::with_config(id, kad::store::MemoryStore::new(id), config);
            kad.set_mode(Some(kad::Mode::Server));
            Hub {
                identify: identify::Behaviour::new(identify::Config::new("/ipfs/0.1.0".into(), key.public())),
                kad,
                relay: relay::Behaviour::new(id, Default::default()),
                streams: libp2p_stream::Behaviour::new(),
            }
        })
        .unwrap()
        .build();
    // Exercise the QUIC upgrade on macOS, where simultaneous TCP opens on
    // loopback are unreliable. Both transports still have to retire the relay.
    let listen = if cfg!(target_os = "macos") { "/ip4/127.0.0.1/udp/0/quic-v1" } else { "/ip4/127.0.0.1/tcp/0" };
    server.listen_on(listen.parse().unwrap()).unwrap();
    let SwarmEvent::NewListenAddr { address, .. } = server.select_next_some().await else { panic!() };
    server.add_external_address(address.clone());
    let seed = address.with(Protocol::P2p(*server.local_peer_id()));
    let records = Arc::<Mutex<HashSet<RecordKey>>>::default();
    let saved = records.clone();
    let control = server.behaviour().streams.new_control();
    tokio::spawn(async move {
        while let Some(event) = server.next().await {
            if let SwarmEvent::Behaviour(HubEvent::Kad(kad::Event::InboundRequest {
                request: kad::InboundRequest::AddProvider { record: Some(record) },
                ..
            })) = event
            {
                assert!(!record.addresses.is_empty());
                assert!(record.addresses.iter().all(|addr| addr.iter().any(|p| p == Protocol::P2pCircuit)));
                saved.lock().unwrap().insert(record.key.clone());
                kad::store::RecordStore::add_provider(server.behaviour_mut().kad.store_mut(), record).unwrap();
            }
        }
    });
    (DiscoveryConfig { no_lan: true, test_network: Some(seed), ..Default::default() }, records, control)
}

fn wait_for(description: &str, ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(18);
    while !ready() {
        assert!(Instant::now() < until, "Timed out waiting for {description}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn defaults_and_isolation() {
    assert!(swarm::bootstrap().iter().all(|a| matches!(a.iter().last(), Some(Protocol::P2p(_)))));
    assert!(DiscoveryConfig::default().internet());
    assert!(!DiscoveryConfig { no_internet: true, ..Default::default() }.internet());
    assert!(!DiscoveryConfig { seed_port: 3000, ..Default::default() }.internet());
    assert!(!DiscoveryConfig { bootstrap: vec!["127.0.0.1:3000".parse().unwrap()], ..Default::default() }.internet());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_discovery_circuit_upgrade_and_native_sync() {
    let (config, records, control) = hub().await;
    let tmp = tempfile::tempdir().unwrap();
    let open = |name: &str| Nova::open(tmp.path().join(name)).unwrap();
    let mut owner = open("owner");
    owner.generate_key("key", None).unwrap();
    let db = owner.create_index("Archive").unwrap();
    let input = tmp.path().join("input");
    let bytes = vec![77; 1_100_000];
    std::fs::write(&input, &bytes).unwrap();
    owner.add_files(&db.id, &[input], &Default::default()).unwrap();
    let genesis = owner.publish(&db.id, "key", None).unwrap();
    owner.rename_index(&db.id, "Archive 2").unwrap();
    let version = owner.publish(&db.id, "key", None).unwrap();
    let private = owner
        .create_private_index(
            "Hidden",
            &crate::IndexKeys { peering: Some(crate::Secret::generate()), encryption: None },
        )
        .unwrap();
    let hidden = owner.publish(&private.id, "key", None).unwrap();
    owner.connect_with(config.clone(), |_| {}).unwrap();
    let hash = |v: &str| crate::parse_hash(v).unwrap();
    wait_for("application, genesis, version records", || records.lock().unwrap().len() >= 3);
    {
        let records = records.lock().unwrap();
        assert!(records.contains(&key(None)));
        assert!(records.contains(&key(Some(&hash(&genesis.id)))));
        assert!(records.contains(&key(Some(&hash(&version.id)))));
        assert!(!records.contains(&key(Some(&hash(&hidden.id)))));
    }
    let peer = owner.network.as_ref().unwrap().discovery.identity.transport_key().public().to_peer_id();
    let (unlisted, _) = owner.files.import_bytes(b"unlisted").unwrap();
    let check = bitswap::check_provider(control, peer, hash(&version.id), unlisted);
    tokio::time::timeout(Duration::from_secs(5), check).await.unwrap();
    let mut reader = open("reader");
    reader.connect_with(config, |_| {}).unwrap();
    let network = &reader.network.as_ref().unwrap().discovery;
    let internet = network.internet.as_ref().unwrap();
    reader.fetch_light(&version.id, Some(&version.signer)).unwrap();
    let peers = internet.endpoints();
    assert_eq!(peers.len(), 1, "cold DHT lookup");
    let target = owner.peer_id().unwrap();
    assert_eq!(hex::encode(peers[0].id.unwrap()), target);
    wait_for("DCUtR direct connection", || {
        reader.peers().iter().any(|p| p.id == target && !p.addr.contains("p2p-circuit"))
    });
    assert_eq!(reader.other_libp2p_peers(), 1, "only the loopback hub is a non-Nova peer");
    let page = reader.search_mode(Some(&genesis.id), "input", 10, 0, crate::SearchMode::Distributed).unwrap();
    assert_eq!(page.hits.len(), 1);
    let hit = reader.file(&genesis.id, 1).unwrap();
    let paths = reader.download(&hit, &[], Some(&tmp.path().join("out")), |_| {}).unwrap();
    assert_eq!(std::fs::read(&paths[0]).unwrap(), bytes);
    let status = reader.replicate(&genesis.id, Default::default()).unwrap();
    assert!(status.chunks_total > 0);
    assert_eq!(status.chunks_held, status.chunks_total);
    owner.rename_index(&db.id, "Archive 3").unwrap();
    let updated = owner.publish(&db.id, "key", None).unwrap();
    wait_for("signed subscription update", || reader.followed().unwrap().iter().any(|k| k.version == updated.id));
    reader.set_private_peers_only(true).unwrap();
    assert!(reader.peers().is_empty());
    assert_eq!(reader.other_libp2p_peers(), 0);
    assert!(internet.lookup(&hash(&version.id), &[], None).is_empty());
    assert!(internet.open(peers[0]).is_err());
    // Joining with no index or invite must also find an online Nova node.
    reader.set_private_peers_only(false).unwrap();
    wait_for("application discovery after resuming", || reader.peers().iter().any(|p| p.id == target));
}
