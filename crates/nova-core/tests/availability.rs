use serde_json::json;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
};
use tensorworks_nova::{protocol, replication::Policy, FetchOutcome, Nova};

const META: u8 = 1;
const A: u8 = 2;
const B: u8 = 4;
const CONTENT: u8 = A | B;
const FULL: u8 = META | CONTENT;

#[test]
#[ignore = "exhaustive loopback outages, run alone"]
fn simultaneous_outages() {
    let home = tempfile::tempdir().unwrap();
    let owner = Nova::open(home.path().join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    let id = owner.create_index("Outages").unwrap().id;
    let data: Vec<_> = (0..(1048576 + 119)).map(|i| (i % 251) as u8).collect();
    let input = home.path().join("payload");
    fs::write(&input, &data).unwrap();
    owner.add_files(&id, &[input], &Default::default()).unwrap();
    let saved = owner.file(&id, 1).unwrap();
    let v = owner.publish(&id, "K", None).unwrap();
    let root = *blake3::hash(&data).as_bytes();
    let addr = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut servers = vec![owner.serve_direct().unwrap()];
    let roles = [FULL, FULL, FULL, META, META, META, CONTENT, CONTENT, CONTENT, A, A, B, B];
    for (i, &role) in roles.iter().enumerate().skip(1) {
        let mut peer = Nova::open(home.path().join(i.to_string())).unwrap();
        peer.set_peers(vec![addr(servers[0].port)]);
        if role == META {
            assert!(matches!(peer.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap(), FetchOutcome::Done { .. }));
        } else {
            assert!(matches!(peer.fetch_light(&v.id, Some(&v.signer)).unwrap(), FetchOutcome::Done { .. }));
            let prefixes = match role {
                A | B => vec![protocol::range_key(&root, if role == A { 0 } else { 1048576 })[..32].to_string()],
                _ => vec![],
            };
            let policy = Policy { metadata: role == FULL, prefixes, budget: None, ..Default::default() };
            let status = peer.replicate(&v.index_id, policy).unwrap();
            assert_eq!((status.failed, status.limited), (0, false));
            assert_eq!(status.metadata_held, u64::from(role == FULL));
            assert_eq!(status.chunks_held, (role & CONTENT).count_ones() as u64);
        }
        servers.push(peer.serve_direct().unwrap());
    }
    for (name, hosts) in [
        ("publisher_and_fetch", &[0, 3][..]),
        ("mirror_2", &[0, 1]),
        ("mirror_3", &[0, 1, 2]),
        ("single_catalog", &[3, 6, 7, 8]),
        ("split_pairs", &[3, 4, 9, 10, 11, 12]),
        ("split_triples", &[3, 4, 5, 6, 7, 8]),
        ("publisher_and_pairs", &[0, 3, 4, 9, 10, 11, 12]),
    ] {
        let mut missing_record = vec![];
        let mut missing_bytes = vec![];
        for down in 0..1usize << hosts.len() {
            let tmp = tempfile::tempdir().unwrap();
            let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
            let mut have = 0;
            let mut peers = vec![];
            for (bit, &host) in hosts.iter().enumerate() {
                if down & (1 << bit) == 0 {
                    have |= roles[host];
                    peers.push(addr(servers[host].port));
                }
            }
            reader.set_peers(peers);
            let hit = reader
                .fetch_light(&v.id, Some(&v.signer))
                .ok()
                .filter(|f| matches!(f, FetchOutcome::Done { .. }))
                .and_then(|_| reader.file(&v.index_id, 1).ok());
            assert_eq!(hit.is_some(), have & META != 0, "{name} down={down} record");
            if hit.is_none() {
                missing_record.push(down);
            }
            let got = reader.download(hit.as_ref().unwrap_or(&saved), &[], Some(&tmp.path().join("out")), |_| {});
            assert_eq!(got.is_ok(), have & CONTENT == CONTENT, "{name} down={down} {got:?}");
            match got {
                Ok(paths) => assert_eq!(fs::read(&paths[0]).unwrap(), data),
                Err(_) => missing_bytes.push(down),
            }
        }
        println!(
            "SCALE {}",
            json!({
                "case":name, "roles":hosts.iter().map(|&h| roles[h]).collect::<Vec<_>>(),
                "missing_record":missing_record, "missing_bytes":missing_bytes
            })
        );
    }
}
