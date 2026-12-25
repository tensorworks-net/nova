//! BEP 52 fixture from libtorrent 2.0.15, v2 only, 64 KiB pieces.
use super::{pieces::Layout, swarm};
use crate::{bencode, entry::Source, protocol, replication::Policy, Nova, BITTORRENT};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::Path,
    time::Duration,
};

const TORRENT: &[u8] = include_bytes!("../../tests/fixtures/v2.torrent");
const HASH: &str = "a2361454441ca48786aa3ebb7165b4026b959b370251ff422cdd5f50f47b3430";
const UNIT: usize = 65536;
const BIG: usize = 4 * UNIT + 18123;

fn payload(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 101 + i / 256 + i / UNIT * 13) % 251) as u8).collect()
}

fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn publisher(root: &Path) -> (Nova, String) {
    let node = Nova::open(root.join("publisher")).unwrap();
    let id = node.create_index("V2").unwrap().id;
    node.set_extension(BITTORRENT, true).unwrap();
    let path = root.join("sample.torrent");
    fs::write(&path, TORRENT).unwrap();
    assert_eq!(node.import_torrents(&id, &[path], &Default::default()).unwrap().added, 1);
    node.generate_key("K", None).unwrap();
    (node, id)
}

#[test]
fn v2_independent_hashes_alignment_and_bounds() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = publisher(tmp.path());
    let row = node.file(&id, 1).unwrap();
    assert_eq!(row.file.fields["infohash"], HASH);
    let list = node.folder_files(&row).unwrap();
    assert_eq!((row.file.name.as_str(), list.len(), list[2].path.as_str()), ("data", 6, "sub/c.dat"));
    let src = Source::from_json(row.file.source.as_ref().unwrap()).unwrap();
    let Source::TorrentV2(mut t) = src else { panic!() };
    let data = bencode::parse_torrent(TORRENT).unwrap().info;
    let layout = Layout::parse(&data, &t).unwrap();
    assert_eq!(layout.interval(2, BIG as u64).unwrap(), 65536..345803);
    assert!(layout.interval(2, BIG as u64 + 1).is_err());
    assert!(layout.interval(6, 1).is_err());
    assert!(layout.indices(&layout.interval(1, 0).unwrap()).is_empty());
    for (index, size, start) in [(0, 1097, 0), (5, 18123, 4 * UNIT), (6, 33000, 0), (12, 1253, 0)] {
        let block = layout.block(index);
        let bytes = payload(size + start);
        assert_eq!(block.size, size as u64);
        assert!(block.verifies(&bytes[start..]));
        assert!(!block.verifies(&bytes[start + 1..]));
        let mut malformed = block.clone();
        malformed.digest[0] = 255;
        assert!(malformed.address().is_err());
        assert!(!malformed.verifies(&bytes[start..]));
        malformed.digest = vec![0; 32].into();
        assert!(malformed.address().is_err());
        assert!(!malformed.verifies(&bytes[start..]));
    }
    // Equal lengths can require different proof heights.
    let mut tail = layout.block(5);
    assert_eq!(tail.digest[0], 2);
    tail.digest[0] = 1;
    assert!(!tail.verifies(&payload(BIG)[4 * UNIT..]));
    assert_eq!(layout.block(1), layout.block(7));
    t.infohash[31] ^= 1; // routing prefix is unchanged
    assert!(Layout::parse(&data, &t).is_err());
}

#[test]
fn v2_refuses_malformed_layers_and_paths() {
    use bencode::Value::*;
    for case in 0..10 {
        let Dict(mut top) = bencode::decode(TORRENT).unwrap() else { panic!() };
        let Dict(mut layers) = top.remove(b"piece layers".as_slice()).unwrap() else { panic!() };
        let Dict(info) = top.get_mut(b"info".as_slice()).unwrap() else { panic!() };
        let Dict(tree) = info.get_mut(b"file tree".as_slice()).unwrap() else { panic!() };
        let Bytes(layer) = layers.values_mut().next().unwrap() else { panic!() };
        match case {
            0 => layer[0] ^= 1,
            1 => layer.truncate(32),
            2 => layers.clear(),
            3 => {
                layers.insert(vec![0; 32], Bytes(vec![0; 32]));
            }
            4 => {
                info.insert(b"piece length".to_vec(), Int(32769));
            }
            5 => {
                info.insert(b"meta version".to_vec(), Int(3));
            }
            6 => {
                tree.insert(b"..".to_vec(), tree.values().next().unwrap().clone());
            }
            7 => {
                tree.insert(vec![], Dict(Default::default()));
            }
            8 => {
                let Dict(file) = tree.get_mut(b"a.txt".as_slice()).unwrap() else { panic!() };
                let Dict(props) = file.get_mut(b"".as_slice()).unwrap() else { panic!() };
                props.insert(b"length".to_vec(), Int(i64::MAX));
            }
            _ => {}
        }
        if case != 9 {
            top.insert(b"piece layers".to_vec(), Dict(layers));
        }
        assert!(bencode::parse_torrent(&bencode::encode(&Dict(top))).is_err(), "case {case}");
    }
    let mut data = TORRENT.to_vec();
    let length = data.windows(7).position(|s| s == b"i65536e").unwrap();
    data.insert(length + 1, b'0');
    assert!(bencode::parse_torrent(&data).is_err());
}

fn with_seed(corrupt: bool, work: impl FnOnce()) {
    let listener = TcpListener::bind(local(0)).unwrap();
    swarm::TEST_PEER.set(Some(listener.local_addr().unwrap()));
    let seed = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("No test connection: {e}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        socket.set_nodelay(true).unwrap();
        let mut hello = [0; 68];
        socket.read_exact(&mut hello).unwrap();
        assert_eq!(hex::encode(&hello[28..48]), &HASH[..40]);
        hello[48..].fill(77);
        socket.write_all(&hello).unwrap();
        let mut interested = [0; 5];
        socket.read_exact(&mut interested).unwrap();
        assert_eq!(interested, [0, 0, 0, 1, 2]);
        socket.write_all(&[0, 0, 0, 3, 5, 255, 248, 0, 0, 0, 1, 1]).unwrap();
        let data = payload(BIG);
        let mut sent = 0;
        let mut req = [0; 17];
        while socket.read_exact(&mut req).is_ok() {
            assert_eq!(req[..5], [0, 0, 0, 13, 6]);
            let field = |i: usize| u32::from_be_bytes(req[i..i + 4].try_into().unwrap()) as usize;
            let (index, offset, len) = (field(5), field(9), field(13));
            let (base, size) = match index {
                0 => (0, 1097),
                1..=5 => ((index - 1) * UNIT, BIG),
                6 => (0, 33000),
                7..=11 => ((index - 7) * UNIT, BIG),
                12 => (0, 1253),
                _ => panic!("invalid ordinal"),
            };
            let pos = base + offset;
            assert!(pos + len <= size && offset + len <= UNIT && len <= 16384);
            let mut msg = ((len + 9) as u32).to_be_bytes().to_vec();
            msg.push(7);
            msg.extend_from_slice(&req[5..13]);
            msg.extend_from_slice(&data[pos..pos + len]);
            if corrupt {
                msg[13] ^= 1;
            }
            // Nova may hang up on a peer that sends wrong data before it has read everything.
            match socket.write_all(&msg) {
                Err(_) if corrupt && sent > 0 => break,
                result => result.unwrap(),
            }
            sent += len;
        }
        assert!(sent > 0);
    });
    work();
    swarm::TEST_PEER.set(None);
    seed.join().unwrap();
}

#[test]
fn v2_download_rejects_bad_peer_then_serves_from_pins() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (node, id) = publisher(root);
    node.set_option(BITTORRENT, crate::SEED, true).unwrap();
    let hit = node.file(&id, 1).unwrap();
    let only = |path: &str| [path.to_string()];
    let dest = root.join("out");
    with_seed(true, || {
        assert!(node.download(&hit, &only("sub/c.dat"), Some(&dest), |_| {}).is_err());
        assert!(!dest.join("data/sub/c.dat").exists());
    });
    with_seed(false, || {
        let result = node.download(&hit, &only("sub/c.dat"), Some(&dest), |_| {}).unwrap();
        assert_eq!(fs::read(&result[0]).unwrap(), payload(BIG));
    });
    assert!(!node.directory().join(super::TORRENTS_DIR).exists());
    node.set_extension(BITTORRENT, false).unwrap();
    let server = node.serve_direct().unwrap();
    let mut copy = Nova::open(root.join("copy")).unwrap();
    copy.set_peers(vec![local(server.port)]);
    let result = copy.download(&hit, &only("sub/dup.dat"), Some(&dest), |_| {}).unwrap();
    assert_eq!(fs::read(&result[0]).unwrap(), payload(BIG));
}

#[test]
fn v2_files_are_read_piece_by_piece() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = publisher(tmp.path());
    let hit = node.file(&id, 1).unwrap();
    let member = node.folder_files(&hit).unwrap().into_iter().find(|f| f.path == "sub/c.dat").unwrap();
    let data = payload(BIG);
    with_seed(false, || {
        let file = node.contents(&hit, Some(&member)).unwrap();
        let (from, to) = (UNIT - 5, UNIT + 5);
        assert_eq!(file.read(from as u64, 10).unwrap(), data[from..to]);
        assert_eq!(file.loaded(), 2 * UNIT as u64);
        let last = BIG - 100;
        assert_eq!(file.read(last as u64, 1000).unwrap(), data[last..]);
        assert_eq!(file.loaded(), (2 * UNIT + BIG % UNIT) as u64);
    });
    node.set_extension(BITTORRENT, false).unwrap();
    let file = node.contents(&hit, Some(&member)).unwrap();
    assert!(file.read(0, 10).unwrap_err().contains("BitTorrent bridge"));
}

#[test]
fn v2_disjoint_volunteers_restore_without_swarm_or_publisher() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (publisher, id) = publisher(root);
    let version = publisher.publish(&id, "K", None).unwrap();
    let server = publisher.serve_direct().unwrap();
    let (catalog, _) = protocol::catalog(&publisher.files, &version.id).unwrap();
    assert_eq!((catalog.bridged, catalog.external_only), (1, 0));
    assert_eq!(catalog.content.count, 11);
    let mut parts = [vec![], vec![]];
    let mut source = publisher.fetcher();
    for i in 0..16 {
        let Ok(items) = crate::distributed::locate(&mut source, catalog.content.clone(), &format!("{i:x}"), true)
        else {
            continue;
        };
        for item in items {
            let group = match &item {
                protocol::Item::Block { ordinal, block, .. } => {
                    assert_eq!(block.algorithm, crate::merkle::ALGORITHM);
                    *ordinal as usize % 2
                }
                _ => 1,
            };
            parts[group].push(item.key().unwrap()[..16].to_owned());
        }
    }
    let mut servers = vec![];
    let mut peers = vec![];
    for (i, prefixes) in parts.into_iter().enumerate() {
        let mut volunteer = Nova::open(root.join(format!("volunteer{i}"))).unwrap();
        volunteer.set_peers(vec![local(server.port)]);
        volunteer.fetch_light(&version.id, Some(&version.signer)).unwrap();
        volunteer.set_extension(BITTORRENT, true).unwrap();
        let budget = 260000;
        let policy = Policy { budget: Some(budget), metadata: false, prefixes, ..Default::default() };
        with_seed(false, || {
            let status = volunteer.replicate(&version.id, policy.clone()).unwrap();
            assert_eq!(status.failed, 0, "{status:?}");
            assert_eq!(status.chunks_held, policy.prefixes.len() as u64);
            assert!(status.used <= budget && budget < BIG as u64);
        });
        assert!(!volunteer.directory().join("fetched").exists());
        assert!(!volunteer.directory().join("torrents").exists());
        volunteer.set_extension(BITTORRENT, false).unwrap();
        let replica = volunteer.serve_direct().unwrap();
        peers.push(local(replica.port));
        servers.push(replica);
    }
    let mut metadata = Nova::open(root.join("metadata")).unwrap();
    metadata.set_peers(vec![local(server.port)]);
    metadata.fetch_light(&version.id, Some(&version.signer)).unwrap();
    let stat = metadata.replicate(&version.id, Policy { content: false, ..Default::default() }).unwrap();
    assert_eq!(stat.metadata_held, 1);
    let meta = metadata.serve_direct().unwrap();
    peers.push(local(meta.port));

    let mut fields = publisher.file(&id, 1).unwrap().file.fields;
    fields.insert("piece_length".into(), 1.into());
    publisher.set_fields(&id, 1, fields).unwrap();
    let next = publisher.publish(&id, "K", None).unwrap();
    assert_eq!(protocol::catalog(&publisher.files, &next.id).unwrap().0.content, catalog.content);
    drop(source);
    drop(server);
    drop(publisher);

    let mut reader = Nova::open(root.join("reader")).unwrap();
    reader.set_peers(peers.clone());
    reader.fetch(&version.id, Some(&version.signer), |_, _| {}).unwrap();
    let hit = reader.file(&version.id, 1).unwrap();
    let out = root.join("output");
    reader.set_peers(peers[1..].to_vec());
    assert!(reader.download(&hit, &["sub/c.dat".into()], Some(&out), |_| {}).is_err());
    assert!(!out.join("data/sub/c.dat").exists());
    drop(reader);

    let source = hit.file.source.as_ref().unwrap();
    let staging = root.join("reader/files").join(format!("{}-2.pieces", source["info_root"].as_str().unwrap()));
    assert_eq!(fs::metadata(&staging).unwrap().len(), UNIT as u64);
    fs::write(staging, vec![0; UNIT]).unwrap();
    let mut reader = Nova::open(root.join("reader")).unwrap();
    reader.set_peers(peers);
    let restored = reader.download(&hit, &[], Some(&out), |_| {}).unwrap();
    assert_eq!(restored.len(), 6);
    for (path, len) in [
        ("a.txt", 1097),
        ("b.empty", 0),
        ("sub/c.dat", BIG),
        ("sub/d.bin", 33000),
        ("sub/dup.dat", BIG),
        ("z.bin", 1253),
    ] {
        assert_eq!(fs::read(out.join("data").join(path)).unwrap(), payload(len));
    }
    drop(servers);
    drop(meta);
}
