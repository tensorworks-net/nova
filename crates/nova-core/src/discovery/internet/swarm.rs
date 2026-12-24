use super::*;
use futures::StreamExt;
use libp2p::{
    autonat, connection_limits,
    core::{
        muxing::StreamMuxerBox,
        transport::{timeout::TransportTimeout, ListenerId},
        upgrade::Version,
        Transport,
    },
    dcutr, dns, identify, kad,
    multiaddr::Protocol,
    noise, ping, quic, relay,
    swarm::{self, ConnectionId, NetworkBehaviour, SwarmEvent},
    tcp, yamux, Swarm,
};

const AMINO: StreamProtocol = StreamProtocol::new("/ipfs/kad/1.0.0");
const HOP: StreamProtocol = StreamProtocol::new("/libp2p/circuit/relay/0.2.0/hop");
const MAX_RELAYS: usize = 2;

// https://docs.ipfs.tech/concepts/public-utilities/#bootstrap
pub(super) fn bootstrap() -> Vec<Multiaddr> {
    [
        "/dnsaddr/sg1.bootstrap.libp2p.io/p2p/QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
        "/dnsaddr/sv15.bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
        "/dnsaddr/am6.bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
        "/dnsaddr/ny5.bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
        "/dnsaddr/va1.bootstrap.libp2p.io/p2p/12D3KooWKnDdG3iXw9eTFijk3EWSunZcFi54Zka4wmtqtt6rPxc8",
    ]
    .iter()
    .map(|a| a.parse().expect("IPFS bootstrap address"))
    .collect()
}

#[derive(NetworkBehaviour)]
#[behaviour(prelude = "libp2p::swarm::derive_prelude")]
struct Behaviour {
    limits: connection_limits::Behaviour,
    relay: relay::client::Behaviour,
    dcutr: dcutr::Behaviour,
    autonat: autonat::Behaviour,
    ping: ping::Behaviour,
    identify: identify::Behaviour,
    kad: kad::Behaviour<kad::store::MemoryStore>,
    streams: libp2p_stream::Behaviour,
}

fn build(pair: libp2p::identity::Keypair, loopback: bool) -> io::Result<Swarm<Behaviour>> {
    let id = pair.public().to_peer_id();
    let (circuit, relay) = relay::client::new(id);
    let circuit = circuit
        .upgrade(Version::V1Lazy)
        .authenticate(noise::Config::new(&pair).map_err(io::Error::other)?)
        .multiplex(yamux::Config::default())
        .map(|(p, s), _| (p, StreamMuxerBox::new(s)));
    let tcp = tcp::tokio::Transport::new(tcp::Config::default().nodelay(true))
        .upgrade(Version::V1Lazy)
        .authenticate(noise::Config::new(&pair).map_err(io::Error::other)?)
        .multiplex(yamux::Config::default())
        .map(|(p, s), _| (p, StreamMuxerBox::new(s)));
    let quic = quic::tokio::Transport::new(quic::Config::new(&pair)).map(|(p, s), _| (p, StreamMuxerBox::new(s)));
    let direct = tcp.or_transport(quic).map(|either, _| either.into_inner());
    // Filter after DNS resolution, including dials suggested by DHT peers.
    let direct =
        if loopback { direct.boxed() } else { libp2p::core::transport::global_only::Transport::new(direct).boxed() };
    let transport = circuit.or_transport(dns::tokio::Transport::system(direct)?).map(|either, _| either.into_inner());
    let mut kad = kad::Behaviour::with_config(id, kad::store::MemoryStore::new(id), kad::Config::new(AMINO));
    kad.set_mode(Some(kad::Mode::Client));
    let behaviour = Behaviour {
        limits: connection_limits::Behaviour::new(
            connection_limits::ConnectionLimits::default()
                .with_max_pending_incoming(Some(32))
                .with_max_pending_outgoing(Some(64))
                .with_max_established_incoming(Some(80))
                .with_max_established(Some(192))
                .with_max_established_per_peer(Some(3)),
        ),
        relay,
        dcutr: dcutr::Behaviour::new(id),
        autonat: autonat::Behaviour::new(id, autonat::Config { throttle_clients_global_max: 0, ..Default::default() }),
        ping: ping::Behaviour::default(),
        identify: identify::Behaviour::new(
            identify::Config::new("/ipfs/0.1.0".into(), pair.public())
                .with_agent_version(format!("nova/{}", env!("CARGO_PKG_VERSION")))
                .with_hide_listen_addrs(true)
                .with_push_listen_addr_updates(true),
        ),
        kad,
        streams: libp2p_stream::Behaviour::new(),
    };
    let mut swarm = Swarm::new(
        TransportTimeout::new(transport, Duration::from_secs(15)).boxed(),
        behaviour,
        id,
        swarm::Config::with_tokio_executor().with_idle_connection_timeout(Duration::from_secs(45)),
    );
    let host = if loopback { "127.0.0.1" } else { "0.0.0.0" };
    swarm.listen_on(format!("/ip4/{host}/tcp/0").parse().unwrap()).map_err(io::Error::other)?;
    let _ = swarm.listen_on(format!("/ip4/{host}/udp/0/quic-v1").parse().unwrap());
    if !loopback {
        let _ = swarm.listen_on("/ip6/::/tcp/0".parse().unwrap());
        let _ = swarm.listen_on("/ip6/::/udp/0/quic-v1".parse().unwrap());
    }
    Ok(swarm)
}

fn ip(addr: &Multiaddr) -> Option<IpAddr> {
    addr.iter().find_map(|p| match p {
        Protocol::Ip4(v) => Some(v.into()),
        Protocol::Ip6(v) => Some(v.into()),
        _ => None,
    })
}

#[derive(Default)]
struct Routing {
    connections: HashMap<ConnectionId, (PeerId, Multiaddr)>,
    relays: HashMap<ListenerId, PeerId>,
    advertised: HashSet<RecordKey>,
    last_query: HashMap<RecordKey, Instant>,
    ready: bool,
    poll: Option<tokio::task::JoinHandle<()>>,
    cursor: usize,
}

impl Routing {
    fn bootstrap(&mut self, swarm: &mut Swarm<Behaviour>, node: &Node) {
        let kad = &mut swarm.behaviour_mut().kad;
        for mut addr in node.seeds.clone() {
            if let Some(Protocol::P2p(peer)) = addr.pop() {
                kad.add_address(&peer, addr);
            }
        }
        let _ = kad.bootstrap();
    }

    fn identified(
        &mut self,
        node: &Node,
        swarm: &mut Swarm<Behaviour>,
        id: PeerId,
        connection: ConnectionId,
        info: identify::Info,
    ) {
        if info.public_key.to_peer_id() != id {
            return;
        }
        if info.protocols.contains(&AMINO) {
            for addr in info.listen_addrs.iter().take(12) {
                swarm.behaviour_mut().kad.add_address(&id, addr.clone());
            }
            if !self.ready {
                self.ready = true;
                self.reconcile(node, swarm);
            }
        }
        let Some((_, addr)) = self.connections.get(&connection) else { return };
        let relayed = addr.iter().any(|p| p == Protocol::P2pCircuit);
        if info.protocols.contains(&HOP)
            && !relayed
            && self.relays.len() < MAX_RELAYS
            && !self.relays.values().any(|r| *r == id)
            && !swarm.behaviour().autonat.nat_status().is_public()
        {
            if let Ok(relay) = addr.clone().with_p2p(id) {
                if let Ok(listener) = swarm.listen_on(relay.with(Protocol::P2pCircuit)) {
                    self.relays.insert(listener, id);
                }
            }
        }
        if !info.protocols.contains(&NOVA) {
            return;
        }
        let Ok(public) = info.public_key.try_into_ed25519() else { return };
        let fingerprint = crate::files::hash_bytes(&public.to_bytes());
        let mut dir = node.shared.directory.lock().unwrap();
        if dir.live.len() >= MAX_PEERS && !dir.live.contains_key(&id) {
            return;
        }
        let endpoint = Endpoint {
            id: Some(fingerprint),
            addr: SocketAddr::new(ip(addr).unwrap_or(IpAddr::from([0; 4])), 0),
            internet: true,
        };
        let rtt = dir.live.get(&id).and_then(|remote| remote.rtt);
        dir.live.insert(id, Remote { endpoint, address: addr.clone(), rtt, seen: Instant::now() });
        node.shared.changed.notify_all();
    }

    fn query(&self, node: &Node, swarm: &mut Swarm<Behaviour>) {
        let mut dir = node.shared.directory.lock().unwrap();
        dir.lookups.retain(|_, q| q.since.elapsed() < Duration::from_secs(60));
        if !self.ready {
            return;
        }
        for (target, q) in dir.lookups.iter_mut().filter(|(_, q)| !q.started).take(4) {
            swarm.behaviour_mut().kad.get_providers(target.clone());
            q.started = true;
        }
    }

    fn reconcile(&mut self, node: &Node, swarm: &mut Swarm<Behaviour>) {
        self.query(node, swarm);
        if !self.ready {
            return;
        }
        let heads = node.files.heads.snapshot();
        let app = key(None);
        let mut keys = vec![app.clone()];
        let connected = !node.shared.directory.lock().unwrap().live.is_empty();
        let mut follows = Vec::new();
        for entry in heads.versions.values() {
            keys.push(key(Some(&entry.dataset)));
            keys.push(key(Some(&entry.hash)));
            if !entry.publisher {
                follows.push(entry.dataset);
            }
        }
        let wanted: HashSet<_> = keys.iter().cloned().collect();
        let reachable = swarm.external_addresses().next().is_some();
        let kad = &mut swarm.behaviour_mut().kad;
        self.last_query.retain(|k, _| wanted.contains(k));
        self.advertised.retain(|k| {
            if reachable && wanted.contains(k) {
                return true;
            }
            kad.stop_providing(k);
            false
        });
        // Bound work even if a profile has thousands of subscriptions.
        let mut budget = 4;
        for k in keys {
            if reachable && !self.advertised.contains(&k) && budget > 0 {
                if kad.start_providing(k.clone()).is_ok() {
                    self.advertised.insert(k.clone());
                }
                budget -= 1;
            }
            let interval = if k == app && !connected { 30 } else { 180 };
            if budget > 0 && self.last_query.get(&k).is_none_or(|t| t.elapsed() > Duration::from_secs(interval)) {
                kad.get_providers(k.clone());
                self.last_query.insert(k, Instant::now());
                budget -= 1;
            }
            if budget == 0 {
                break;
            }
        }
        if !follows.is_empty() && self.poll.as_ref().is_none_or(|p| p.is_finished()) {
            let dir = node.shared.directory.lock().unwrap();
            let peers: Vec<_> = dir.live.values().map(|r| r.endpoint).collect();
            let count = follows.len() * peers.len();
            let work: Vec<_> = (0..count.min(4))
                .map(|i| {
                    let idx = (i + self.cursor) % count;
                    (peers[idx % peers.len()], follows[idx / peers.len()])
                })
                .collect();
            self.cursor = self.cursor.wrapping_add(work.len());
            if !work.is_empty() {
                self.poll = Some(node.poll_heads(work));
            }
        }
    }

    fn event(&mut self, node: &Node, swarm: &mut Swarm<Behaviour>, event: SwarmEvent<BehaviourEvent>) {
        use SwarmEvent::*;
        match event {
            ConnectionEstablished { peer_id, connection_id, endpoint, .. } => {
                let addr = match &endpoint {
                    libp2p::core::ConnectedPoint::Listener { local_addr, .. } if endpoint.is_relayed() => {
                        local_addr.clone()
                    }
                    _ => endpoint.get_remote_address().clone(),
                };
                self.connections.insert(connection_id, (peer_id, addr.clone()));
                if endpoint.is_relayed() {
                    node.shared.directory.lock().unwrap().upgrading.insert(peer_id, Instant::now());
                } else {
                    // libp2p-stream can select any connection. Retire the circuit
                    // once DCUtR has authenticated a direct connection.
                    for (&conn, (id, remote)) in &self.connections {
                        if *id == peer_id && remote.iter().any(|p| p == Protocol::P2pCircuit) {
                            swarm.close_connection(conn);
                        }
                    }
                }
            }
            ConnectionClosed { peer_id, connection_id, num_established, endpoint, .. } => {
                self.connections.remove(&connection_id);
                let mut dir = node.shared.directory.lock().unwrap();
                if num_established == 0 {
                    dir.live.remove(&peer_id);
                }
                if endpoint.is_relayed() {
                    dir.upgrading.remove(&peer_id);
                    node.shared.changed.notify_all();
                }
            }
            Behaviour(BehaviourEvent::Dcutr(dcutr::Event { remote_peer_id, result: Err(_) })) => {
                node.shared.directory.lock().unwrap().upgrading.remove(&remote_peer_id);
                node.shared.changed.notify_all();
            }
            ListenerClosed { listener_id, .. } => {
                self.relays.remove(&listener_id);
            }
            ExternalAddrConfirmed { .. } | ExternalAddrExpired { .. } => {
                for k in self.advertised.drain() {
                    swarm.behaviour_mut().kad.stop_providing(&k);
                }
            }
            Behaviour(BehaviourEvent::Identify(identify::Event::Received { peer_id, connection_id, info, .. })) => {
                self.identified(node, swarm, peer_id, connection_id, info);
            }
            Behaviour(BehaviourEvent::Ping(ping::Event { peer, result: Ok(rtt), .. })) => {
                if let Some(remote) = node.shared.directory.lock().unwrap().live.get_mut(&peer) {
                    remote.seen = Instant::now();
                    remote.rtt = Some(rtt);
                }
            }
            Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                result: kad::QueryResult::StartProviding(Err(error)),
                ..
            })) => {
                self.advertised.remove(error.key());
            }
            Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                result: kad::QueryResult::GetProviders(Ok(kad::GetProvidersOk::FoundProviders { key, providers })),
                ..
            })) => {
                let mut dir = node.shared.directory.lock().unwrap();
                for peer in providers {
                    if peer == *swarm.local_peer_id() {
                        continue;
                    }
                    if let Some(query) = dir.lookups.get_mut(&key) {
                        if query.providers.len() < MAX_PEERS {
                            query.providers.insert(peer);
                        }
                    }
                    // Dial now, while the address is held by the Kademlia query.
                    if dir.live.len() < MAX_PEERS && !swarm.is_connected(&peer) {
                        let _ = swarm.dial(peer);
                    }
                }
                node.shared.changed.notify_all();
            }
            _ => (),
        }
    }
}

pub(super) async fn run(node: &Node) -> io::Result<()> {
    let identity = node.identity.id();
    let mut swarm = build(node.identity.transport_key(), cfg!(test))?;
    let mut control = swarm.behaviour().streams.new_control();
    let mut incoming = control.accept(NOVA).map_err(io::Error::other)?;
    let mut ipfs = control.accept(bitswap::PROTOCOL).map_err(io::Error::other)?;
    let mut routing = Routing::default();
    node.shared.directory.lock().unwrap().control = Some(control.clone());
    routing.bootstrap(&mut swarm, node);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut seconds = 0u64;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if node.identity.id() != identity || crate::access::private_only(node.files.base()) {
                    return Ok(());
                }
                seconds += 1;
                if seconds.is_multiple_of(30) {
                    // Keep the useful Nova connections active. Allow idle
                    // routing-only connections to expire normally.
                    let dir = node.shared.directory.lock().unwrap();
                    swarm.behaviour_mut().identify.push(dir.live.keys().copied());
                }
                if seconds.is_multiple_of(60) && swarm.connected_peers().next().is_none() {
                    routing.ready = false;
                    routing.bootstrap(&mut swarm, node);
                }
                if seconds == 2 || seconds.is_multiple_of(5) {
                    routing.reconcile(node, &mut swarm);
                }
            }
            _ = node.shared.query.notified() => routing.query(node, &mut swarm),
            Some((peer, stream)) = incoming.next() => {
                // The secure transport authenticates the peer before Identify
                // finishes. The first inbound request may arrive before Identify.
                if let Some((_, addr)) = routing.connections.values().find(|(id, _)| *id == peer) {
                    let source = ip(addr).unwrap_or(IpAddr::from([0; 4]));
                    net::serve_internet(&node.slots, source, stream, node.files.clone(), node.identity.clone());
                }
            }
            Some((peer, stream)) = ipfs.next() => {
                if tasks.len() < 8 {
                    tasks.spawn(bitswap::serve(node.files.clone(), control.clone(), peer, stream));
                }
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => (),
            event = swarm.select_next_some() => routing.event(node, &mut swarm, event),
        }
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires internet access to the public IPFS routing network"]
async fn read_only_public_bootstrap() {
    // No profile, provider announcements or Nova listeners.
    let mut swarm = build(libp2p::identity::Keypair::generate_ed25519(), false).unwrap();
    let kad = &mut swarm.behaviour_mut().kad;
    for mut addr in bootstrap() {
        let Some(Protocol::P2p(id)) = addr.pop() else { panic!() };
        kad.add_address(&id, addr);
    }
    kad.bootstrap().unwrap();
    let query = async {
        let mut looked_up = false;
        loop {
            match swarm.select_next_some().await {
                SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received { info, .. }))
                    if !looked_up && info.protocols.contains(&AMINO) =>
                {
                    looked_up = true;
                    swarm.behaviour_mut().kad.get_providers(key(None));
                }
                SwarmEvent::Behaviour(BehaviourEvent::Kad(kad::Event::OutboundQueryProgressed {
                    result: kad::QueryResult::GetProviders(Ok(_)),
                    stats,
                    step,
                    ..
                })) if step.last => {
                    assert!(stats.num_successes() > 0);
                    eprintln!("Successful public DHT requests: {}", stats.num_successes());
                    break;
                }
                SwarmEvent::OutgoingConnectionError { error, .. } if !looked_up => {
                    eprintln!("Bootstrap dial failed: {error}")
                }
                _ => (),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(75), query).await.unwrap();
}
