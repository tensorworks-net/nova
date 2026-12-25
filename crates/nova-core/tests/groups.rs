use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
};
use tensorworks_nova::{
    protocol,
    replication::{Policy, PreservationGroup, Status},
    FetchOutcome, Nova, Published,
};

fn addr(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn setup(base: &Path, count: usize, size: usize) -> (Nova, Published, Vec<Vec<u8>>) {
    let owner = Nova::open(base.join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    let id = owner.create_index("Internal").unwrap().id;
    owner.configure(&id, &protocol::Config { depth: 0, ..Default::default() }).unwrap();
    let mut data = vec![];
    for i in 0..count {
        let file = base.join(format!("payload{i}"));
        // Budgets here are in disk blocks, so nothing may shrink.
        let mut bytes = vec![0; size];
        blake3::Hasher::new().update(&[i as u8]).finalize_xof().fill(&mut bytes);
        fs::write(&file, &bytes).unwrap();
        owner.add_files(&id, &[file], &Default::default()).unwrap();
        data.push(bytes);
    }
    let v = owner.publish(&id, "K", None).unwrap();
    (owner, v, data)
}

fn follower(base: &Path, i: usize, source: SocketAddr, v: &Published) -> Nova {
    let mut n = Nova::open(base.join(format!("peer{i}"))).unwrap();
    n.set_peers(vec![source]);
    assert!(matches!(n.fetch_light(&v.id, Some(&v.signer)).unwrap(), FetchOutcome::Done { .. }));
    n
}

fn policy(domain: &str) -> Policy {
    Policy {
        budget: None,
        group: Some(PreservationGroup { name: "archive".into(), domain: domain.into(), members: vec![] }),
        ..Default::default()
    }
}

fn sync(n: &Nova, v: &Published) -> Status {
    let prev = n.replication_snapshot().unwrap().datasets.remove(0);
    let s = n.replicate(&v.index_id, prev.policy).unwrap();
    assert_eq!(s.failed, 0, "{s:?}");
    s
}

#[test]
fn six_members_repair_without_publisher_and_verify_before_releasing() {
    let home = tempfile::tempdir().unwrap();
    let (owner, v, data) = setup(home.path(), 24, 129);
    let source = owner.serve_direct().unwrap();
    let mut clients: Vec<_> = (0..6).map(|i| follower(home.path(), i, addr(source.port), &v)).collect();
    let servers: Vec<_> = clients.iter().map(|n| n.serve_direct().unwrap()).collect();
    let duplicate = clients[1].serve_direct().unwrap();
    let roster: Vec<_> = clients.iter().map(|n| n.peer_identity().unwrap().peer_id).collect();
    let peers =
        |i: usize, first: usize| (first..6).filter(|&j| i != j).map(|j| addr(servers[j].port)).collect::<Vec<_>>();
    for (i, n) in clients.iter_mut().enumerate() {
        let mut all = peers(i, 0);
        all.push(addr(source.port));
        all.push(addr(duplicate.port));
        n.set_peers(all);
        let mut closed = policy(&format!("rack{}", i / 2));
        closed.group.as_mut().unwrap().members = roster.clone();
        let s = n.replicate(&v.index_id, closed).unwrap();
        assert_eq!(s.metadata_held, 24);
        assert_eq!(s.failed, 0);
        assert_eq!(s.group.unwrap().members, i + 1);
    }
    drop(source);
    drop(owner);
    let file = |n: &Nova, bytes: &[u8]| {
        let key = protocol::range_key(blake3::hash(bytes).as_bytes(), 0);
        n.directory().join("replicas").join(&v.index_id).join(format!("r{key}"))
    };
    let mut handoffs = 0;
    for round in 0..2 {
        for (i, n) in clients.iter_mut().enumerate() {
            n.set_peers(peers(i, 0));
            let s = sync(n, &v);
            let g = s.group.unwrap();
            assert_eq!((g.members, g.domains), (6, 3));
            handoffs += g.verified_handoffs;
            if round == 1 {
                assert_eq!((s.observed, s.below_target, g.below_domains, g.unavailable), (48, 0, 0, 0));
                assert_eq!(s.chunks_held, g.assigned_chunks);
            }
        }
    }
    assert!(handoffs > 0);
    for bytes in &data {
        for rack in clients.chunks(2) {
            assert_eq!(rack.iter().filter(|n| file(n, bytes).is_file()).count(), 1);
        }
    }
    let first = data.iter().position(|b| file(&clients[0], b).is_file()).unwrap();
    let mut reader = follower(home.path(), 6, addr(servers[4].port), &v);
    reader.set_peers(vec![addr(servers[4].port), addr(servers[5].port)]);
    let hit = reader.file(&v.index_id, first as u64 + 1).unwrap();
    let paths = reader.download(&hit, &[], Some(&home.path().join("out")), |_| {}).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), data[first]);

    for (i, n) in clients.iter_mut().enumerate().skip(1) {
        n.set_peers(peers(i, 1));
        let s = sync(n, &v);
        assert_eq!(s.group.unwrap().members, 5);
        if i == 1 {
            assert_eq!(s.chunks_held, 24);
        }
    }
    let damaged = file(&clients[0], &data[first]);
    fs::write(&damaged, b"broken").unwrap();
    for (i, n) in clients.iter_mut().enumerate().skip(1) {
        n.set_peers(peers(i, 0));
        let s = sync(n, &v);
        if i == 1 {
            assert_eq!(s.chunks_held, 24);
        }
    }
    let extra = file(&clients[1], &data[first]);
    let g = sync(&clients[1], &v).group.unwrap();
    assert_eq!((g.retained_chunks, g.failed_handoffs), (1, 1));
    assert!(extra.is_file());
    let restarted = Nova::open(clients[0].directory()).unwrap();
    clients[0] = restarted;
    clients[0].set_peers(peers(0, 0));
    sync(&clients[0], &v);
    assert_eq!(sync(&clients[1], &v).group.unwrap().verified_handoffs, 1);
    assert!(!extra.exists());
    assert!(fs::metadata(damaged).unwrap().len() > 129);
}

/// Open groups cannot trust replacement claims from arbitrary identities.
#[test]
fn open_group_keeps_copies_that_strangers_offer_to_replace() {
    let home = tempfile::tempdir().unwrap();
    let (owner, v, _) = setup(home.path(), 12, 129);
    let source = owner.serve_direct().unwrap();
    let mut nodes: Vec<_> = (0..4).map(|i| follower(home.path(), i, addr(source.port), &v)).collect();
    let servers: Vec<_> = nodes.iter().map(|n| n.serve_direct().unwrap()).collect();
    let mut p = policy("home");
    p.target = 2;
    assert_eq!(nodes[0].replicate(&v.index_id, p.clone()).unwrap().chunks_held, 12);
    for round in 0..3 {
        for (i, n) in nodes.iter_mut().enumerate() {
            n.set_peers(servers.iter().map(|s| addr(s.port)).chain([addr(source.port)]).collect());
            if round == 0 && i > 0 {
                p.group.as_mut().unwrap().domain = format!("claimed{i}");
                n.replicate(&v.index_id, p.clone()).unwrap();
            }
            let s = sync(n, &v);
            if i == 0 {
                let g = s.group.unwrap();
                assert_eq!((s.chunks_held, g.verified_handoffs), (12, 0));
                assert!(round == 0 || g.retained_chunks > 0);
            }
        }
    }
}

#[test]
fn scope_roster_and_same_domain_shortage() {
    let home = tempfile::tempdir().unwrap();
    let (owner, v, _) = setup(home.path(), 2, 60);
    let source = owner.serve_direct().unwrap();
    let mut nodes: Vec<_> = (0..4).map(|i| follower(home.path(), i, addr(source.port), &v)).collect();
    let servers: Vec<_> = nodes.iter().map(|n| n.serve_direct().unwrap()).collect();
    let mut list = nodes[..2].iter().map(|n| n.peer_identity().unwrap().peer_id).collect::<Vec<_>>();
    let mut p = policy("one");
    p.target = 2;
    p.group.as_mut().unwrap().members = list.clone();
    assert!(nodes[2].replicate(&v.index_id, p.clone()).is_err());
    assert!(nodes[2].replication_status().unwrap().datasets.is_empty());
    nodes[0].replicate(&v.index_id, p.clone()).unwrap();
    list.reverse();
    p.group.as_mut().unwrap().members = list;
    nodes[1].replicate(&v.index_id, p.clone()).unwrap();
    let mut open = policy("two");
    open.target = 2;
    nodes[2].replicate(&v.index_id, open.clone()).unwrap();
    open.group.as_mut().unwrap().name = "different".into();
    nodes[3].replicate(&v.index_id, open).unwrap();
    for (i, n) in nodes.iter_mut().enumerate() {
        n.set_peers(servers.iter().map(|s| addr(s.port)).chain([addr(source.port)]).collect());
        let s = sync(n, &v);
        let g = s.group.unwrap();
        assert_eq!(g.members, if i < 2 { 2 } else { 1 });
        assert_eq!((g.domains, g.below_domains, g.unavailable), (1, 4, 0));
        assert_eq!(s.below_target, if i < 2 { 0 } else { 4 });
    }
    let mut other = policy("two");
    other.target = 3;
    nodes[3].replicate(&v.index_id, other).unwrap();
    assert_eq!(sync(&nodes[2], &v).group.unwrap().members, 1);
    let mut invalid = p.clone();
    invalid.group.as_mut().unwrap().members.push("z".repeat(64));
    assert!(invalid.validate().is_err());
    assert!(Policy { prefixes: vec!["aa".into()], ..p.clone() }.validate().is_err());
    assert!(Policy { metadata: false, ..p.clone() }.validate().is_err());
    assert!(Policy { content: false, ..p }.validate().is_err());
    assert!(policy("").validate().is_err());
    let previous: Policy = serde_json::from_str(r#"{"target":4,"content":false}"#).unwrap();
    assert!(previous.group.is_none());
}

#[test]
fn limited_primary_uses_overflow_and_reports_uncovered_data() {
    let home = tempfile::tempdir().unwrap();
    let (owner, v, _) = setup(home.path(), 8, 65536);
    let source = owner.serve_direct().unwrap();
    let mut nodes: Vec<_> = (0..3).map(|i| follower(home.path(), i, addr(source.port), &v)).collect();
    let servers: Vec<_> = nodes.iter().map(|n| n.serve_direct().unwrap()).collect();
    for (i, n) in nodes.iter_mut().enumerate() {
        n.set_peers(servers.iter().map(|s| addr(s.port)).chain([addr(source.port)]).collect());
        let mut p = policy(&i.to_string());
        p.target = 2;
        if i == 0 {
            p.budget = Some(122880);
        }
        let s = n.replicate(&v.index_id, p).unwrap();
        assert_eq!(s.metadata_held, 8);
        if i == 0 {
            assert!(s.limited && s.used <= 122880);
            assert_eq!((s.chunks_held, s.group.unwrap().unavailable), (0, 8));
        }
    }
    drop(source);
    for n in &nodes {
        sync(n, &v);
    }
    for n in &nodes[1..] {
        let s = sync(n, &v);
        let g = s.group.unwrap();
        assert_eq!((s.chunks_held, s.below_target, g.below_domains, g.constrained_peers), (8, 0, 0, 1));
    }
    assert!(nodes[1].replication_limit(Some(122880)).is_err());
    assert_eq!(nodes[1].replication_status().unwrap().limit, None);
    assert!(nodes[1].replicate(&v.index_id, Policy { budget: Some(122880), ..policy("1") }).is_err());
    assert_eq!(sync(&nodes[1], &v).chunks_held, 8);
}

#[test]
fn roster_space_and_signed_version_isolation() {
    let home = tempfile::tempdir().unwrap();
    let (owner, v, _) = setup(home.path(), 1, 512);
    let source = owner.serve_direct().unwrap();
    let a = follower(home.path(), 0, addr(source.port), &v);
    let mut b = follower(home.path(), 1, addr(source.port), &v);
    let mut p = policy("A");
    let mut roster = (0..98).map(|i| format!("{i:064x}")).collect::<Vec<_>>();
    roster.push(a.peer_identity().unwrap().peer_id);
    roster.push(b.peer_identity().unwrap().peer_id);
    p.group.as_mut().unwrap().members = roster;
    let old = a.replicate(&v.index_id, p.clone()).unwrap();
    assert_eq!(old.used, a.replication_status().unwrap().used);
    let node = a.serve_direct().unwrap();
    b.set_peers(vec![addr(source.port), addr(node.port)]);
    p.group.as_mut().unwrap().domain = "B".into();
    assert_eq!(b.replicate(&v.index_id, p.clone()).unwrap().group.unwrap().members, 2);
    let id = owner.indexes().unwrap().remove(0).id;
    owner.rename_index(&id, "Next").unwrap();
    let next = owner.publish(&id, "K", None).unwrap();
    b.fetch_light(&next.id, Some(&v.signer)).unwrap();
    assert_eq!(sync(&b, &next).group.unwrap().members, 1);
    a.fetch_light(&next.id, Some(&v.signer)).unwrap();
    assert_eq!(sync(&b, &next).group.unwrap().members, 1);
    sync(&a, &next);
    assert_eq!(sync(&b, &next).group.unwrap().members, 2);
}

/// A closed group whose members each form a domain and have settled on where everything belongs.
fn settled(
    base: &Path,
    count: usize,
    target: u16,
    files: usize,
) -> (Published, Vec<Vec<u8>>, Vec<Nova>, Vec<SocketAddr>) {
    let (owner, v, data) = setup(base, files, 129);
    let source = owner.serve_direct().unwrap();
    let mut nodes: Vec<_> = (0..count).map(|i| follower(base, i, addr(source.port), &v)).collect();
    let servers: Vec<_> = nodes.iter().map(|n| n.serve_direct().unwrap()).collect();
    let roster: Vec<_> = nodes.iter().map(|n| n.peer_identity().unwrap().peer_id).collect();
    for (i, n) in nodes.iter_mut().enumerate() {
        n.set_peers(servers.iter().map(|s| addr(s.port)).chain([addr(source.port)]).collect());
        let mut p = policy(&i.to_string());
        p.target = target;
        p.group.as_mut().unwrap().members = roster.clone();
        n.replicate(&v.index_id, p).unwrap();
    }
    drop(source);
    for _ in 0..3 {
        nodes.iter().for_each(|n| drop(sync(n, &v)));
    }
    // The servers run until the test process ends.
    let ports = servers.into_iter().map(|s| addr(std::mem::ManuallyDrop::new(s).port)).collect();
    (v, data, nodes, ports)
}
fn stored(n: &Nova, v: &Published, bytes: &[u8]) -> std::path::PathBuf {
    let key = protocol::range_key(blake3::hash(bytes).as_bytes(), 0);
    n.directory().join("replicas").join(&v.index_id).join(format!("r{key}"))
}

#[test]
fn the_rarest_missing_copy_comes_before_the_rest_and_before_rereading() {
    let home = tempfile::tempdir().unwrap();
    let (v, data, nodes, _) = settled(home.path(), 3, 3, 12);
    let at = |n: usize, item: usize| stored(&nodes[n], &v, &data[item]);
    assert!((0..3).all(|n| (0..12).all(|i| at(n, i).is_file())));
    let whole = fs::read(at(0, 0)).unwrap();
    fs::write(at(0, 0), b"broken").unwrap();
    for item in 1..12 {
        fs::remove_file(at(0, item)).unwrap();
    }
    fs::remove_file(at(1, 7)).unwrap();
    let mut seen = vec![];
    let policy = nodes[0].replication_snapshot().unwrap().datasets.remove(0).policy;
    let s = nodes[0]
        .replicate_with_progress(&v.index_id, policy, |_| {
            let present: Vec<_> = (1..12).filter(|i| at(0, *i).is_file()).collect();
            seen.push((present, fs::read(at(0, 0)).unwrap() == whole));
        })
        .unwrap();
    assert_eq!(seen[0], (vec![7], false));
    let mended = seen.iter().position(|(present, _)| present.len() == 11).unwrap();
    assert!(!seen[mended].1, "read what it held before copying what it lacked");
    assert_eq!((s.chunks_held, s.failed), (12, 0));
    assert_eq!(fs::read(at(0, 0)).unwrap(), whole);
}

#[test]
fn an_announced_departure_never_lowers_the_number_of_copies() {
    let home = tempfile::tempdir().unwrap();
    let (v, data, nodes, _) = settled(home.path(), 4, 2, 24);
    let count = |d: &Vec<u8>, from| (from..4).filter(|n: &usize| stored(&nodes[*n], &v, d).is_file()).count();
    let copies = |from: usize| data.iter().map(|d| count(d, from)).collect::<Vec<_>>().into_iter();
    let held = data.iter().filter(|d| stored(&nodes[0], &v, d).is_file()).count();
    assert!(held > 0 && copies(0).all(|n| n == 2) && copies(1).any(|n| n < 2));

    nodes[0].leave_group(&v.index_id, true).unwrap();
    for round in 0..3 {
        for n in &nodes {
            let g = sync(n, &v).group.unwrap();
            assert_eq!((g.domains, g.unavailable), (3, 0));
            assert!(copies(0).all(|n| n >= 2), "round {round}");
        }
    }
    assert!(copies(1).all(|n| n == 2));
    let s = sync(&nodes[0], &v);
    let g = s.group.unwrap();
    assert_eq!((g.leaving, g.retained_chunks, s.chunks_held, s.metadata_held), (true, 0, 0, 24));
    assert_eq!(sync(&nodes[1], &v).group.unwrap().leaving_peers, 1);

    // Staying after all takes its share back.
    nodes[0].leave_group(&v.index_id, false).unwrap();
    for _ in 0..3 {
        nodes.iter().for_each(|n| drop(sync(n, &v)));
    }
    assert!(copies(0).all(|n| n == 2) && copies(1).any(|n| n < 2));

    nodes[0].leave_group(&v.index_id, true).unwrap();
    nodes[0].remove_replication(&v.index_id).unwrap();
    assert!(nodes[0].leave_group(&v.index_id, true).is_err());
}

#[test]
fn a_departure_may_leave_fewer_members_than_the_target() {
    let home = tempfile::tempdir().unwrap();
    let (v, data, nodes, _) = settled(home.path(), 3, 3, 8);
    fs::remove_file(stored(&nodes[1], &v, &data[0])).unwrap();
    nodes[2].leave_group(&v.index_id, true).unwrap();
    // One replacement is missing, so the last copies stay until it is back.
    sync(&nodes[2], &v);
    assert!(stored(&nodes[2], &v, &data[0]).is_file());
    for _ in 0..3 {
        nodes.iter().for_each(|n| drop(sync(n, &v)));
    }
    assert_eq!(sync(&nodes[2], &v).chunks_held, 0);
    assert!(data.iter().all(|d| nodes[..2].iter().all(|n| stored(n, &v, d).is_file())));

    let mut open = policy("open");
    open.target = 2;
    nodes[0].replicate(&v.index_id, open).unwrap();
    assert!(nodes[0].leave_group(&v.index_id, true).unwrap_err().contains("allowed peers"));
}
